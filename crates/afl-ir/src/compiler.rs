use std::collections::BTreeMap;

use afl_lang::{Span, ast::*};
use serde_json::{Value as Json, json};

use crate::authority::{Decision, OwnerGroups};
use crate::catalog;
use crate::model::{Bound, Edge, Scope};
use crate::{Compilation, Ir, Location, Opcode, Result, SourceMap, Trust, Type, Value, error};

pub(crate) type Props<'s> = BTreeMap<&'s str, &'s Expression<'s>>;

pub(crate) fn properties<'s>(props: &'s [Property<'s>]) -> Result<Props<'s>> {
    let mut result = Props::new();
    for prop in props {
        insert(&mut result, &prop.kind.name, &prop.kind.value)?;
    }
    Ok(result)
}

pub(crate) fn insert<'s, T>(
    map: &mut BTreeMap<&'s str, T>,
    name: &Name<'s>,
    value: T,
) -> Result<()> {
    if map.insert(name.kind, value).is_some() {
        return Err(error(
            "E0102",
            name.span,
            format!("duplicate name `{}`", name.kind),
        ));
    }
    Ok(())
}

pub(crate) fn only(props: &Props<'_>, names: &[&str]) -> Result<()> {
    for (&key, expr) in props {
        if !names.contains(&key) {
            return Err(error(
                if key == "placement" { "E0901" } else { "E0201" },
                expr.span,
                format!("unsupported property `{key}`"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn decode(token: &str, span: Span) -> Result<String> {
    serde_json::from_str(token).map_err(|_| error("E0201", span, "invalid string literal"))
}

pub(crate) fn string(expr: &Expression<'_>) -> Option<String> {
    match expr.kind {
        ExpressionKind::Literal(Literal::String(s)) => decode(s, expr.span).ok(),
        _ => None,
    }
}

pub(crate) fn integer(expr: &Expression<'_>) -> Option<u64> {
    match expr.kind {
        ExpressionKind::Literal(Literal::Int(s)) => {
            s.parse::<i64>().ok().and_then(|n| n.try_into().ok())
        }
        _ => None,
    }
}

pub(crate) fn required<'s>(
    props: &Props<'s>,
    name: &str,
    span: Span,
    code: &'static str,
) -> Result<&'s Expression<'s>> {
    props
        .get(name)
        .copied()
        .ok_or_else(|| error(code, span, format!("missing `{name}`")))
}

pub(crate) fn duration(expr: &Expression<'_>) -> Result<u64> {
    let n = match expr.kind {
        ExpressionKind::Literal(Literal::Duration(s)) => magnitude(
            s,
            &[
                ("ms", 1),
                ("s", 1000),
                ("m", 60_000),
                ("h", 3_600_000),
                ("d", 86_400_000),
            ],
        ),
        _ => None,
    };
    n.filter(|n| *n > 0)
        .ok_or_else(|| error("E0702", expr.span, "expected a positive finite duration"))
}

pub(crate) fn magnitude(s: &str, units: &[(&str, u64)]) -> Option<u64> {
    units.iter().find_map(|(unit, scale)| {
        s.strip_suffix(unit)?
            .parse::<u64>()
            .ok()?
            .checked_mul(*scale)
            .filter(|n| i64::try_from(*n).is_ok())
    })
}

pub(crate) fn path_text(path: &Path<'_>) -> String {
    path.kind
        .iter()
        .map(|p| p.kind)
        .collect::<Vec<_>>()
        .join(".")
}

pub(crate) fn within(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|tail| tail.starts_with('/'))
}

pub(crate) fn expect(value: &Value, ty: &Type, span: Span) -> Result<()> {
    if ty.accepts(&value.ty) {
        return Ok(());
    }
    Err(error(
        "E0201",
        span,
        format!("expected {ty:?}, found {:?}", value.ty),
    ))
}

#[derive(Clone)]
pub(crate) struct Subflow<'s> {
    pub params: &'s [Node<Field<'s>>],
    pub result: &'s TypeNode<'s>,
    pub limits: Option<&'s Header<'s>>,
    pub body: &'s Block<'s>,
}

type TypeNode<'s> = afl_lang::ast::Type<'s>;

#[derive(Clone)]
pub(crate) struct Compiler<'s> {
    pub tools_selected: bool,
    pub legacy_tools: Option<BTreeMap<String, Json>>,
    pub tool_names: crate::tools::ToolNames<'s>,
    pub imports: BTreeMap<&'s str, String>,
    pub defaults: BTreeMap<String, Props<'s>>,
    pub schemas: BTreeMap<String, Type>,
    pub agents: BTreeMap<(&'s str, String), &'s Agent<'s>>,
    pub templates: BTreeMap<&'s str, &'s Agent<'s>>,
    pub subflows: BTreeMap<&'s str, Subflow<'s>>,
    pub stack: Vec<&'s str>,
    pub decisions: BTreeMap<String, Decision>,
    pub hook_bounds: BTreeMap<String, Bound>,
    pub step_hooks: Vec<crate::control::StepHook<'s>>,
    pub forward_exhaust_scopes: Vec<crate::control::ForwardExhaustScope<'s>>,
    pub in_hook: bool,
    pub checking_exhaust_guard: bool,
    pub owners: Option<&'s OwnerGroups>,
    pub trust: Option<&'s crate::trust::VerifiedTrust>,
    pub file: &'s str,
    pub source: &'s str,
    pub current_workflow: &'s str,
    pub opcodes: Vec<Opcode>,
    pub edges: Vec<Edge>,
    pub spans: BTreeMap<String, Location>,
    pub inline_expressions: usize,
}

pub(crate) fn check_rc1(program: &Program<'_>) -> Result<()> {
    if let Some(feature) = program
        .deferred
        .iter()
        .find(|feature| feature.kind != DeferredFeature::Settled)
    {
        return Err(error(
            "E0901",
            feature.span,
            format!("{:?} is deferred beyond RC1", feature.kind),
        ));
    }
    for declaration in &program.declarations {
        if let DeclarationKind::Import { specifier, .. } = &declaration.kind
            && catalog::deferred(&decode(specifier.kind, specifier.span)?)
        {
            return Err(error(
                "E0901",
                specifier.span,
                "package is deferred beyond RC1",
            ));
        }
    }
    Ok(())
}

pub(crate) fn compile<'s>(
    program: &'s Program<'s>,
    file: &'s str,
    source: &'s str,
    source_digest: &str,
    owners: Option<&'s OwnerGroups>,
    resolved_imports: &BTreeMap<String, String>,
    trust: Option<&'s crate::trust::VerifiedTrust>,
) -> Result<Compilation> {
    compile_inner(
        program,
        file,
        source,
        source_digest,
        owners,
        resolved_imports,
        Mode::Current(trust),
    )
    .map(|(compiled, _)| compiled)
}

pub(crate) enum Mode<'a> {
    Current(Option<&'a crate::trust::VerifiedTrust>),
    LegacyPreview,
}

pub(crate) fn compile_inner<'s>(
    program: &'s Program<'s>,
    file: &'s str,
    source: &'s str,
    source_digest: &str,
    owners: Option<&'s OwnerGroups>,
    resolved_imports: &BTreeMap<String, String>,
    mode: Mode<'s>,
) -> Result<(Compilation, Option<BTreeMap<String, Json>>)> {
    let (trust, legacy_tools) = match mode {
        Mode::Current(trust) => (trust, None),
        Mode::LegacyPreview if program.tool_contract.is_none() => (None, Some(BTreeMap::new())),
        Mode::LegacyPreview => {
            return Err(error(
                "tools.contract_mismatch",
                program.span,
                "migration preview expects legacy source without a tool contract",
            ));
        }
    };
    check_rc1(program)?;
    let mut compiler = Compiler {
        tools_selected: program.tool_contract.is_some(),
        legacy_tools,
        tool_names: BTreeMap::new(),
        imports: BTreeMap::new(),
        defaults: BTreeMap::new(),
        schemas: BTreeMap::new(),
        agents: BTreeMap::new(),
        templates: BTreeMap::new(),
        subflows: BTreeMap::new(),
        stack: Vec::new(),
        decisions: BTreeMap::new(),
        hook_bounds: BTreeMap::new(),
        step_hooks: Vec::new(),
        forward_exhaust_scopes: Vec::new(),
        in_hook: false,
        checking_exhaust_guard: false,
        owners,
        trust,
        file,
        source,
        current_workflow: "",
        opcodes: Vec::new(),
        edges: Vec::new(),
        spans: BTreeMap::new(),
        inline_expressions: 0,
    };
    let mut workflows = BTreeMap::new();
    let mut raw_schemas: BTreeMap<&'s str, (Span, &'s [Node<Field<'s>>])> = BTreeMap::new();
    for decl in &program.declarations {
        match &decl.kind {
            DeclarationKind::Import { specifier, alias } => {
                let package = decode(specifier.kind, specifier.span)?;
                if let Some(selector) = resolved_imports.get(&package) {
                    insert(&mut compiler.imports, alias, selector.clone())?;
                    continue;
                }
                if !catalog::known_package(&package) {
                    return Err(error(
                        "E0102",
                        specifier.span,
                        "unresolved RC1 package selector",
                    ));
                }
                insert(&mut compiler.imports, alias, package)?;
            }
            DeclarationKind::Tool(_) => {}
            DeclarationKind::Schema { name, fields } => {
                if is_reserved_schema_name(name.kind) {
                    return Err(error(
                        "E0201",
                        name.span,
                        format!(
                            "schema name `{}` collides with a built-in AFL type",
                            name.kind
                        ),
                    ));
                }
                if fields.is_empty() {
                    return Err(error(
                        "E0201",
                        name.span,
                        format!("schema `{}` must declare at least one field", name.kind),
                    ));
                }
                if fields.len() > MAX_SCHEMA_FIELDS {
                    return Err(error(
                        "E0201",
                        name.span,
                        format!(
                            "schema `{}` declares {} fields, exceeding maximum {}",
                            name.kind,
                            fields.len(),
                            MAX_SCHEMA_FIELDS
                        ),
                    ));
                }
                if raw_schemas
                    .insert(name.kind, (name.span, fields.as_slice()))
                    .is_some()
                {
                    return Err(error(
                        "E0201",
                        name.span,
                        format!("duplicate schema `{}`", name.kind),
                    ));
                }
            }
            DeclarationKind::Defaults {
                package,
                properties: props,
            } => {
                let p = &package.kind;
                let version = p.version.as_ref().ok_or_else(|| {
                    error("E0102", package.span, "package defaults require a version")
                })?;
                let key = format!(
                    "@{}/{}@{}",
                    p.namespace.kind,
                    path_text(&p.path),
                    version.kind
                );
                if !catalog::known_package(&key) {
                    return Err(error("E0102", package.span, "unknown defaults package"));
                }
                let props = properties(props)?;
                let legacy_agent_defaults =
                    compiler.legacy_tools.is_some() && key == catalog::AGENT;
                if let Some(expr) = props.get("accepts").or_else(|| {
                    (!legacy_agent_defaults)
                        .then(|| props.get("tools"))
                        .flatten()
                }) {
                    if !compiler.tools_selected && compiler.tool_choices("", Some(expr)).is_err() {
                        return Err(crate::tools::contract_required(expr.span));
                    }
                    return Err(error(
                        "E0407",
                        expr.span,
                        "defaults cannot declare agent tools; use agent accepts and per-call tools",
                    ));
                }
                let mut allowed = vec![
                    "timeout",
                    "retries",
                    "retry_backoff",
                    "cancel_grace",
                    "reconcile_timeout",
                ];
                if legacy_agent_defaults {
                    allowed.extend(
                        super::steps::AGENT_PROPS.iter().copied().filter(|key| {
                            !matches!(*key, "accepts" | "agent" | "context" | "input")
                        }),
                    );
                }
                only(&props, &allowed)?;
                super::steps::validate_timing(&props)?;
                if compiler.defaults.insert(key, props).is_some() {
                    return Err(error("E0102", package.span, "duplicate package defaults"));
                }
            }
            DeclarationKind::Agent(agent) if agent.template => {
                insert(&mut compiler.templates, &agent.name, agent)?;
            }
            DeclarationKind::Agent(agent) => compiler.register_agent(agent, "")?,
            DeclarationKind::Subflow {
                name,
                params,
                result,
                limits,
                body,
            } => {
                insert(
                    &mut compiler.subflows,
                    name,
                    Subflow {
                        params,
                        result,
                        limits: limits.as_ref(),
                        body,
                    },
                )?;
            }
            DeclarationKind::Workflow { name, body } => insert(&mut workflows, name, body)?,
            DeclarationKind::Monitor { .. } => unreachable!("parser reports a deferral"),
        }
    }
    if !raw_schemas.is_empty() {
        let mut resolved = BTreeMap::new();
        for &schema_name in raw_schemas.keys() {
            let mut visiting = Vec::new();
            let mut nodes = 0usize;
            resolve_user_schema(
                &compiler,
                &raw_schemas,
                schema_name,
                0,
                &mut nodes,
                &mut visiting,
                &mut resolved,
            )?;
        }
        compiler.schemas = resolved.into_iter().map(|(k, v)| (k, v.ty)).collect();
    }
    let [(name, body)] = workflows
        .into_iter()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_: Vec<_>| error("E0102", program.span, "expected exactly one workflow"))?;
    for decl in &program.declarations {
        if let DeclarationKind::Tool(tool @ ToolDeclaration::Binding { .. }) = &decl.kind {
            compiler.declare_tool("", tool)?;
        }
    }
    for decl in &program.declarations {
        if let DeclarationKind::Tool(tool @ ToolDeclaration::List { .. }) = &decl.kind {
            compiler.declare_tool("", tool)?;
        }
    }
    for agent in compiler.templates.values().copied().collect::<Vec<_>>() {
        compiler.agent_properties(agent)?;
    }
    for agent in compiler.agents.values().copied().collect::<Vec<_>>() {
        compiler.agent_properties(agent)?;
    }
    let compiled = compiler.workflow(name, body, source_digest)?;
    Ok((compiled, compiler.legacy_tools))
}

impl<'s> Compiler<'s> {
    pub(crate) fn emit(
        &mut self,
        path: &str,
        op: &'static str,
        operands: Json,
        span: Span,
    ) -> Result<()> {
        if self
            .spans
            .insert(path.into(), Location::new(self.file, self.source, span))
            .is_some()
        {
            return Err(error(
                "E0102",
                span,
                format!("duplicate structural path `{path}`"),
            ));
        }
        self.opcodes.push(Opcode {
            path: path.into(),
            op: op.into(),
            operands,
        });
        Ok(())
    }

    pub(crate) fn register_agent(&mut self, agent: &'s Agent<'s>, path: &str) -> Result<()> {
        if self
            .agents
            .insert((agent.name.kind, path.into()), agent)
            .is_some()
        {
            return Err(error("E0102", agent.name.span, "duplicate agent"));
        }
        Ok(())
    }

    pub(crate) fn resolve_type(&self, node: &TypeNode<'_>) -> Result<Type> {
        let invalid = || error("E0201", node.span, "unknown or unsupported type");
        Ok(match &node.kind {
            TypeKind::Tuple(items) => Type::Tuple(
                items
                    .iter()
                    .map(|item| self.resolve_type(item))
                    .collect::<Result<_>>()?,
            ),
            TypeKind::Union(items) => Type::Union(
                items
                    .iter()
                    .map(|item| self.resolve_type(item))
                    .collect::<Result<_>>()?,
            ),
            TypeKind::Named { path, args } => {
                let name = path_text(path);
                match (name.as_str(), args.as_slice()) {
                    ("List" | "Optional" | "Maybe", [item]) => {
                        let TypeArgument::Type(item) = &item.kind else {
                            return Err(invalid());
                        };
                        let item = Box::new(self.resolve_type(item)?);
                        if name == "List" {
                            Type::List(item)
                        } else {
                            Type::Optional(item)
                        }
                    }
                    ("Receipt" | "DecisionReceipt", [item]) => {
                        if !matches!(item.kind, TypeArgument::String(_) | TypeArgument::Type(_)) {
                            return Err(invalid());
                        }
                        Type::Receipt
                    }
                    ("Grant", [item]) => {
                        if !matches!(item.kind, TypeArgument::String(_) | TypeArgument::Type(_)) {
                            return Err(invalid());
                        }
                        Type::Grant
                    }
                    ("Int", [range]) => {
                        int_range(range)?;
                        Type::scalar("Int")
                    }
                    ("Text", [range]) => {
                        let (min, _) = int_range(range)?;
                        if min < 0 {
                            return Err(invalid());
                        }
                        Type::scalar("Text")
                    }
                    (
                        "Int" | "Text" | "Bool" | "Duration" | "Bytes" | "Uri" | "Principal"
                        | "Digest" | "Identifier" | "ArtifactRef" | "Timestamp" | "Size"
                        | "EntryHandle",
                        [],
                    ) => Type::scalar(&name),
                    (_, []) => {
                        if let Some(local) = self.schemas.get(&name) {
                            local.clone()
                        } else {
                            let (alias, name) = name.split_once('.').ok_or_else(invalid)?;
                            self.imports
                                .get(alias)
                                .and_then(|pkg| catalog::domain(pkg, name))
                                .ok_or_else(invalid)?
                        }
                    }
                    _ => return Err(invalid()),
                }
            }
        })
    }

    pub(crate) fn fields(
        &mut self,
        fields: &'s [Node<Field<'s>>],
        scope: &mut Scope,
        policy: bool,
    ) -> Result<(Value, Vec<Json>)> {
        let mut values = BTreeMap::new();
        let mut types = Vec::new();
        for field in fields {
            let Field {
                name,
                ty,
                within,
                default,
            } = &field.kind;
            let ty_resolved = self.resolve_type(ty)?;
            if !ty_resolved.bindable() {
                return Err(error(
                    "E0201",
                    ty.span,
                    "input type cannot carry receipts or authority handles",
                ));
            }
            let mut value = Value::new(
                ty_resolved.clone(),
                if policy {
                    Trust::PolicyLiteral
                } else {
                    Trust::Untrusted
                },
                Json::Null,
            );
            let range = type_range(ty)?;
            value.range = range;
            if let Some(within) = within {
                let allowed = match self.lookup_path(scope, within) {
                    Ok(allowed) => allowed,
                    Err(err)
                        if ty_resolved == Type::scalar("Principal")
                            || ty_resolved == Type::list(Type::scalar("Principal")) =>
                    {
                        let path = path_text(within);
                        if let Ok(group) = self.named_owner_group(scope, &path, within.span) {
                            if self
                                .owners
                                .is_some_and(|owners| !owners.contains_key(&group))
                            {
                                return Err(error(
                                    "E0406",
                                    within.span,
                                    "unknown pinned owner group in within refinement",
                                ));
                            }
                            Value::new(
                                Type::list(Type::scalar("Principal")),
                                Trust::PolicyLiteral,
                                json!({"ref": path}),
                            )
                        } else {
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                };
                self.check_within(&value, &allowed, within.span)?;
                if !allowed.trust.satisfies(Trust::VerifiedOp) {
                    return Err(error(
                        "E0402",
                        within.span,
                        "input refinement requires a trusted allowlist",
                    ));
                }
                value.within = allowed.expression["ref"].as_str().map(str::to_owned);
            }
            let default = default
                .as_ref()
                .map(|expr| self.expected_expr(scope, expr, &ty_resolved))
                .transpose()?;
            if let Some(default) = &default {
                check_range(default, range, field.span)?;
            }
            types.push(json!({"name": name.kind, "type": ty_resolved, "range": range, "within": value.within, "default": default}));
            insert(&mut values, name, value)?;
        }
        Ok((
            Value::record(
                values
                    .into_iter()
                    .map(|(name, value)| (name.into(), value))
                    .collect(),
            ),
            types,
        ))
    }

    fn workflow(
        &mut self,
        name: &'s str,
        body: &'s WorkflowBody<'s>,
        source_digest: &str,
    ) -> Result<Compilation> {
        self.current_workflow = name;
        let mut inputs = Vec::new();
        let mut scope = Scope::default();
        let mut limits = None;
        for header in &body.headers {
            if let HeaderKind::Policy(fields) = &header.kind {
                if scope.values.contains_key("policy") {
                    return Err(error("E0102", header.span, "duplicate policy block"));
                }
                let (record, declarations) = self.fields(fields, &mut scope, true)?;
                scope
                    .values
                    .insert("policy".into(), record.reference("policy"));
                self.emit("$policy", "policy", json!(declarations), header.span)?;
            }
        }
        for header in &body.headers {
            match &header.kind {
                HeaderKind::Inputs(fields) => {
                    if scope.values.contains_key("in") {
                        return Err(error("E0102", header.span, "duplicate inputs block"));
                    }
                    let (record, declarations) = self.fields(fields, &mut scope, false)?;
                    scope.values.insert("in".into(), record.reference("in"));
                    inputs = declarations;
                }
                HeaderKind::Limits(props) => {
                    if limits.replace((properties(props)?, header.span)).is_some() {
                        return Err(error("E0102", header.span, "duplicate limits block"));
                    }
                }
                HeaderKind::Policy(_) => {}
            }
        }
        let bound = self.statements(&mut scope, "", &body.statements)?;
        let bound = self.charge_hooks(bound, "", Some(name))?;
        let outputs = if let Some(outputs) = &body.outputs {
            let values = self.record(&mut scope, &outputs.kind)?;
            if !values.ty.bindable() {
                return Err(error(
                    "E0501",
                    outputs.span,
                    "workflow outputs cannot export authority handles",
                ));
            }
            if values.escaped_entry_handle || values.ty.contains_entry_handle() {
                return Err(error(
                    "E0407",
                    outputs.span,
                    "workflow outputs cannot export an arm-local EntryHandle",
                ));
            }
            let values: Vec<_> = values
                .fields
                .into_iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect();
            self.emit("$outputs", "outputs", json!(values), outputs.span)?;
            values
        } else {
            Vec::new()
        };
        self.check_limits(
            "$limits",
            &scope,
            limits.as_ref().map(|(props, span)| (props, *span)),
            bound,
            body.span,
        )?;
        let mut ir = Ir {
            schema: "afl/ir@7".into(),
            afl_version: 1,
            tool_contract: self.tools_selected.then(|| crate::tools::CONTRACT.into()),
            workflow_id: name.into(),
            ir_digest: String::new(),
            inputs,
            outputs,
            opcodes: std::mem::take(&mut self.opcodes),
            edges: std::mem::take(&mut self.edges),
            opt_mode: "none".into(),
        };
        if let Some(trust) = self.trust {
            trust
                .bind_mutation_policies(&mut ir)
                .map_err(|message| error("E0401", body.span, message))?;
        }
        // Identity mode preserves all operations and their observable order.
        ir.ir_digest = ir.compute_digest();
        Ok(Compilation {
            source_map: SourceMap {
                schema: "afl/sourcemap@1".into(),
                source_digest: source_digest.into(),
                ir_digest: ir.ir_digest.clone(),
                spans: std::mem::take(&mut self.spans),
            },
            ir,
        })
    }

    pub(crate) fn check_limits(
        &mut self,
        path: &str,
        scope: &Scope,
        limits: Option<(&Props<'s>, Span)>,
        bound: Bound,
        span: Span,
    ) -> Result<Bound> {
        let Some((props, limit_span)) = limits else {
            if bound.active_ms == 0
                && bound.wait_ms == 0
                && bound.child_admission_wait_ms == 0
                && bound.child_suspended_ms == 0
                && bound.parent_slot_reacquire_wait_ms == 0
                && bound.agent_attempts == 0
            {
                return Ok(Bound::default());
            }
            return Err(error(
                "E0701",
                span,
                "effectful workflow or subflow requires wall limits",
            ));
        };
        only(
            props,
            &[
                "max_active_wall",
                "max_wall",
                "max_cost_usd",
                "on_budget_threshold",
                "max_subrun_depth",
            ],
        )?;
        let active = duration(required(props, "max_active_wall", limit_span, "E0701")?)?;
        let wall = duration(required(props, "max_wall", limit_span, "E0701")?)?;
        if active > wall {
            return Err(error(
                "E0701",
                limit_span,
                format!("max_active_wall ({active}ms) exceeds max_wall ({wall}ms)"),
            ));
        }
        let max_subrun_depth = props
            .get("max_subrun_depth")
            .map(|value| {
                let depth = integer(value).ok_or_else(|| {
                    error(
                        "E0701",
                        value.span,
                        "max_subrun_depth must be a nonnegative integer literal",
                    )
                })?;
                if depth > u64::from(crate::MAX_SUBRUN_DEPTH) {
                    return Err(error(
                        "E0701",
                        value.span,
                        format!("max_subrun_depth cannot exceed {}", crate::MAX_SUBRUN_DEPTH),
                    ));
                }
                Ok(depth as u8)
            })
            .transpose()?;
        let effective_max_depth = max_subrun_depth.unwrap_or(crate::MAX_SUBRUN_DEPTH);
        if bound.max_subrun_depth > effective_max_depth {
            return Err(error(
                "E0701",
                limit_span,
                format!(
                    "spawn_subrun requires depth {} which exceeds max_subrun_depth {}",
                    bound.max_subrun_depth, effective_max_depth
                ),
            ));
        }
        let mut cost_expr = None;
        let cost = props
            .get("max_cost_usd")
            .map(|value| {
                if let Some(n) = integer(value).filter(|n| *n > 0) {
                    return Ok(n);
                }
                let mut eval_scope = scope.clone();
                let evaluated = self.expected_expr(&mut eval_scope, value, &Type::scalar("Int"))?;
                let Some((min, max)) = evaluated.range else {
                    return Err(error(
                        "E0701",
                        value.span,
                        "expected a positive integer cost ceiling",
                    ));
                };
                if min <= 0 || max < min {
                    return Err(error(
                        "E0701",
                        value.span,
                        "expected a positive integer cost ceiling",
                    ));
                }
                cost_expr = Some(evaluated.expression);
                u64::try_from(max).map_err(|_| {
                    error(
                        "E0701",
                        value.span,
                        "expected a positive integer cost ceiling",
                    )
                })
            })
            .transpose()?;
        if bound.agent_attempts > 0 && cost.is_none() {
            return Err(error(
                "E0701",
                limit_span,
                "agent attempts require max_cost_usd",
            ));
        }
        let mut threshold = None;
        let mut pause_bound = Bound::default();
        if let Some(value) = props.get("on_budget_threshold") {
            let ExpressionKind::Record(items) = &value.kind else {
                return Err(error(
                    "E0701",
                    value.span,
                    "expected budget threshold record",
                ));
            };
            let props = properties(items)?;
            let action = required(&props, "action", value.span, "E0701")?;
            let percent = required(&props, "percent", value.span, "E0701")?;
            let Some(percent @ 1..=100) = integer(percent).filter(|_| cost.is_some()) else {
                return Err(error(
                    "E0701",
                    value.span,
                    "expected a threshold from 1 to 100 and max_cost_usd",
                ));
            };
            match &action.kind {
                ExpressionKind::Name(name) if name.kind == "notify" => {
                    only(&props, &["action", "percent"])?;
                    threshold = Some(percent);
                }
                ExpressionKind::Name(name) if name.kind == "pause_for_decide" => {
                    if scope.restrict_decisions {
                        return Err(error(
                            "E0701",
                            value.span,
                            "this block cannot pause for a decision",
                        ));
                    }
                    only(
                        &props,
                        &["action", "percent", "quorum", "expires", "max_pauses"],
                    )?;
                    let quorum = required(&props, "quorum", value.span, "E0503")?;
                    let (quorum, group) = self.quorum(scope, quorum)?;
                    if let Some(owners) = self.owners {
                        crate::authority::verify_quorum(
                            owners,
                            &group,
                            quorum,
                            &[],
                            &[],
                            value.span,
                        )?;
                    }
                    let expires = duration(required(&props, "expires", value.span, "E0702")?)?;
                    let max_pauses = props.get("max_pauses").map_or(Ok(1), |expr| {
                        integer(expr).filter(|n| *n > 0).ok_or_else(|| {
                            error("E0701", expr.span, "expected a positive finite max_pauses")
                        })
                    })?;
                    pause_bound = Bound {
                        wait_ms: expires,
                        ..Bound::default()
                    }
                    .multiply(max_pauses, value.span)?;
                    let pause_path = path
                        .strip_suffix("$limits")
                        .expect("limits path")
                        .to_owned()
                        + "$budget_pause";
                    let mut pause_operands = json!({
                        "percent": percent, "max_pauses": max_pauses, "max_cost_usd": cost,
                        "choice": ["resume_within_cap"], "authorized_choices": ["resume_within_cap"],
                        "authority": {
                            "quorum": {"group": group, "k": quorum},
                            "require_groups": [], "all_of_groups": [],
                            "exclude": [{"expression": {"ref": "run.started_by"}}],
                            "allow_self_approval": false
                        },
                        "expires_ms": expires, "bind": []
                    });
                    if let Some(expr) = &cost_expr {
                        pause_operands["max_cost_usd_expr"] = expr.clone();
                    }
                    self.emit(&pause_path, "decide", pause_operands, value.span)?;
                }
                _ => {
                    return Err(error(
                        "E0701",
                        action.span,
                        "unknown budget threshold action",
                    ));
                }
            }
        }
        let bound = bound.add(pause_bound, limit_span)?;
        let total_wait_ms = bound
            .wait_ms
            .checked_add(bound.child_admission_wait_ms)
            .and_then(|v| v.checked_add(bound.child_suspended_ms))
            .and_then(|v| v.checked_add(bound.parent_slot_reacquire_wait_ms))
            .ok_or_else(|| {
                error(
                    "E0701",
                    limit_span,
                    format!(
                        "wall wait bound overflow with max_active_wall {active}ms and max_wall {wall}ms"
                    ),
                )
            })?;
        if active < bound.active_ms
            || active
                .checked_add(total_wait_ms)
                .is_none_or(|total| wall < total)
        {
            return Err(error(
                "E0701",
                limit_span,
                format!(
                    "critical path requires {}ms active and {}ms wait (decide: {}ms, child_admission: {}ms, child_suspended: {}ms, parent_reacquire: {}ms) \
                     with max_active_wall {active}ms and max_wall {wall}ms",
                    bound.active_ms,
                    total_wait_ms,
                    bound.wait_ms,
                    bound.child_admission_wait_ms,
                    bound.child_suspended_ms,
                    bound.parent_slot_reacquire_wait_ms,
                ),
            ));
        }
        let mut limits_operands = json!({
            "max_active_wall_ms": active,
            "max_wall_ms": wall,
            "max_cost_usd": cost,
            "budget_notify_percent": threshold,
            "bound": bound,
        });
        if let Some(depth) = max_subrun_depth {
            limits_operands["max_subrun_depth"] = json!(depth);
        }
        if let Some(expr) = cost_expr {
            limits_operands["max_cost_usd_expr"] = expr;
        }
        self.emit(path, "limits", limits_operands, limit_span)?;
        Ok(pause_bound)
    }

    pub(crate) fn charge_hooks(
        &self,
        mut bound: Bound,
        prefix: &str,
        workflow: Option<&str>,
    ) -> Result<Bound> {
        if self.hook_bounds.is_empty() {
            return Ok(bound);
        }
        let step_count = bound.steps;
        let in_region = |path: &str| prefix.is_empty() || within(path, prefix);
        let epochs = |path: &str| {
            self.opcodes
                .iter()
                .filter(|parent| in_region(&parent.path))
                .try_fold(1u64, |count, parent| {
                    let epochs = match parent.op.as_str() {
                        "for_each" | "for" | "revise" if within(path, &parent.path) => parent
                            .operands["upper_bound"]
                            .as_u64()
                            .expect("compiled loop bound"),
                        "monitor"
                            if parent.operands["handler_path"]
                                .as_str()
                                .is_some_and(|handler| within(path, handler)) =>
                        {
                            parent.operands["max_events_upper"]
                                .as_u64()
                                .expect("compiled monitor event bound")
                        }
                        _ => 1,
                    };
                    count.checked_mul(epochs)
                })
        };
        for op in self.opcodes.iter().filter(|op| {
            op.op == "hook"
                && (in_region(&op.path) || self.step_hooks.iter().any(|hook| hook.path == op.path))
        }) {
            let location = &self.spans[&op.path];
            let span = Span {
                start: location.byte_start,
                end: location.byte_end,
            };
            if workflow.is_some_and(|workflow| op.operands["workflow"] != workflow) {
                return Err(error("E0301", span, "hook must name its workflow"));
            }
            let event = op.operands["event"].as_str().expect("verified hook event");
            let target = op.operands["target"].as_str();
            let decision_matches = |path: &str, target: &str| {
                path.strip_suffix("/approval")
                    .unwrap_or(path)
                    .rsplit('/')
                    .next()
                    == Some(target)
            };
            let fires = match (event, target) {
                ("on_decision_requested", Some(target)) if !in_region(&op.path) => self
                    .decisions
                    .keys()
                    .filter(|path| in_region(path) && decision_matches(path, target))
                    .try_fold(0u64, |count, path| count.checked_add(epochs(path)?))
                    .ok_or_else(|| error("E0701", span, "hook firing bound overflows"))?,
                ("on_decision_requested" | "on_exhaust", _) | (_, Some(_))
                    if !in_region(&op.path) =>
                {
                    let overflow = || error("E0701", span, "hook firing bound overflows");
                    self.opcodes
                        .iter()
                        .filter(|step| {
                            in_region(&step.path)
                                && target.is_none_or(|target| {
                                    step.path.rsplit('/').next() == Some(target)
                                })
                                && match event {
                                    "on_decision_requested" => step.op == "decide",
                                    "on_exhaust" => {
                                        matches!(step.op.as_str(), "monitor" | "revise" | "grant")
                                    }
                                    _ => step.is_step(),
                                }
                                && !self.opcodes.iter().any(|op| {
                                    in_region(&op.path)
                                        && matches!(
                                            op.op.as_str(),
                                            "hook" | "cleanup" | "obligation"
                                        )
                                        && within(&step.path, &op.path)
                                })
                        })
                        .try_fold(0u64, |count, step| count.checked_add(epochs(&step.path)?))
                        .ok_or_else(overflow)?
                }
                ("on_decision_requested", Some(target)) => {
                    let mut decisions = self
                        .decisions
                        .iter()
                        .filter(|(path, _)| decision_matches(path, target));
                    let decision = decisions.next();
                    if workflow.is_some() && (decision.is_none() || decisions.next().is_some()) {
                        return Err(error(
                            "E0301",
                            span,
                            "hook target must identify exactly one decision",
                        ));
                    }
                    if decision.is_some_and(|(_, decision)| decision.depth == 0) {
                        1
                    } else {
                        step_count
                    }
                }
                ("on_budget_threshold", _) => 1,
                ("on_exhaust", Some(target)) => {
                    let mut fires = None::<u64>;
                    let overflow = || error("E0701", span, "exhaust hook firing bound overflows");
                    for target in self.opcodes.iter().filter(|op| {
                        matches!(op.op.as_str(), "monitor" | "revise" | "grant")
                            && op.path.rsplit('/').next() == Some(target)
                            && in_region(&op.path)
                    }) {
                        let epochs = epochs(&target.path).ok_or_else(overflow)?;
                        fires = Some(
                            fires
                                .unwrap_or(0)
                                .checked_add(epochs)
                                .ok_or_else(overflow)?,
                        );
                    }
                    if workflow.is_some() && fires.is_none() {
                        return Err(error(
                            "E0301",
                            span,
                            "on_exhaust hook target must identify a monitor, revise or grant",
                        ));
                    }
                    fires.unwrap_or(1)
                }
                (_, target) => {
                    if workflow.is_some()
                        && let Some(target) = target
                        && !self
                            .opcodes
                            .iter()
                            .any(|op| op.is_step() && op.path.rsplit('/').next() == Some(target))
                    {
                        return Err(error("E0301", span, "hook target must identify a step"));
                    }
                    step_count
                }
            };
            // An iteration can register a drain hook even if it executes no
            // calls of its own. Account for every enclosing loop's epochs.
            let fires = if event == "on_drain" {
                let registrations = epochs(&op.path).ok_or_else(|| {
                    error("E0701", span, "drain hook registration bound overflows")
                })?;
                fires.max(registrations)
            } else {
                fires
            };
            bound = bound.add(self.hook_bounds[&op.path].multiply(fires, span)?, span)?;
        }
        Ok(bound)
    }
}

impl Ir {
    /// Check whether a forward exhaustion hook can capture its external bindings.
    pub fn exhaust_hook_captures_bound<'a>(
        hook: &str,
        opcodes: impl IntoIterator<Item = (&'a str, &'a Json)>,
        bound: impl Fn(&str) -> bool,
    ) -> bool {
        fn references_bound(value: &Json, hook: &str, bound: &impl Fn(&str) -> bool) -> bool {
            if let Some(path) = value.get("ref").and_then(Json::as_str) {
                let root = path.split('.').next().unwrap_or(path);
                return within(root, hook) || root.starts_with("$expression") || bound(root);
            }
            match value {
                Json::Object(fields) if fields.len() == 1 && fields.contains_key("literal") => true,
                Json::Object(fields) => fields.iter().all(|(key, value)| {
                    if matches!(key.as_str(), "args" | "fields" | "record")
                        && let Some(fields) = value.as_object()
                    {
                        fields
                            .values()
                            .all(|value| references_bound(value, hook, bound))
                    } else {
                        references_bound(value, hook, bound)
                    }
                }),
                Json::Array(items) => items.iter().all(|item| references_bound(item, hook, bound)),
                _ => true,
            }
        }
        opcodes
            .into_iter()
            .filter(|(path, _)| *path == hook || within(path, hook))
            .all(|(_, operands)| {
                let memory_bound = |path: &str| within(path, hook) || bound(path);
                let memory = &operands["memory"];
                memory.as_str().is_none_or(memory_bound)
                    && memory.as_array().is_none_or(|items| {
                        items
                            .iter()
                            .all(|item| item["path"].as_str().is_none_or(memory_bound))
                    })
                    && references_bound(operands, hook, &bound)
            })
    }
}

pub(crate) fn type_range(ty: &TypeNode<'_>) -> Result<Option<(i64, i64)>> {
    match &ty.kind {
        TypeKind::Named { path, args }
            if path_text(path) == "Int"
                && matches!(args.as_slice(), [arg] if matches!(arg.kind, TypeArgument::Range { .. })) =>
        {
            int_range(&args[0]).map(Some)
        }
        _ => Ok(None),
    }
}

pub(crate) fn check_range(value: &Value, required: Option<(i64, i64)>, span: Span) -> Result<()> {
    let Some((min, max)) = required else {
        return Ok(());
    };
    let actual = value
        .range
        .or_else(|| value.expression["literal"].as_i64().map(|n| (n, n)));
    if actual.is_some_and(|(low, high)| low >= min && high <= max) {
        return Ok(());
    }
    Err(error(
        "E0201",
        span,
        "value cannot be proven to satisfy the declared integer range",
    ))
}

fn int_range(node: &Node<TypeArgument<'_>>) -> Result<(i64, i64)> {
    if let TypeArgument::Range { start, end } = &node.kind
        && let (Ok(min), Ok(max)) = (start.kind.parse::<i64>(), end.kind.parse::<i64>())
        && min <= max
    {
        return Ok((min, max));
    }
    Err(error("E0201", node.span, "invalid bounded integer range"))
}

const MAX_SCHEMA_FIELDS: usize = 64;
const MAX_SCHEMA_DEPTH: usize = 8;
const MAX_SCHEMA_NODES: usize = 256;

fn is_reserved_schema_name(name: &str) -> bool {
    matches!(
        name,
        "Bool"
            | "Int"
            | "Text"
            | "Duration"
            | "Timestamp"
            | "Uri"
            | "Identifier"
            | "Principal"
            | "Digest"
            | "ArtifactRef"
            | "Bytes"
            | "Size"
            | "EntryHandle"
            | "List"
            | "Optional"
            | "Maybe"
            | "Receipt"
            | "DecisionReceipt"
            | "Grant"
            | "Context"
            | "Group"
            | "Provider"
    )
}

struct ResolvedSchema {
    ty: Type,
    nodes: usize,
    depth: usize,
}

fn type_tree_metrics(ty: &Type) -> (usize, usize) {
    match ty {
        Type::List(inner) | Type::Optional(inner) => {
            let (n, d) = type_tree_metrics(inner);
            (n.saturating_add(1), d.saturating_add(1))
        }
        Type::Tuple(items) => {
            let mut nodes = 1usize;
            let mut max_depth = 0usize;
            for item in items {
                let (n, d) = type_tree_metrics(item);
                nodes = nodes.saturating_add(n);
                max_depth = max_depth.max(d.saturating_add(1));
            }
            (nodes, max_depth)
        }
        Type::Schema(_, fields) | Type::Record(fields) => {
            let mut nodes = 1usize;
            let mut max_depth = 0usize;
            for field_ty in fields.values() {
                let (n, d) = type_tree_metrics(field_ty);
                nodes = nodes.saturating_add(n);
                max_depth = max_depth.max(d.saturating_add(1));
            }
            (nodes, max_depth)
        }
        Type::Union(variants) => {
            let mut nodes = 1usize;
            let mut max_depth = 0usize;
            for variant in variants {
                let (n, d) = type_tree_metrics(variant);
                nodes = nodes.saturating_add(n);
                max_depth = max_depth.max(d.saturating_add(1));
            }
            (nodes, max_depth)
        }
        _ => (1, 0),
    }
}

fn resolve_user_schema<'s>(
    compiler: &Compiler<'s>,
    raw_schemas: &BTreeMap<&'s str, (Span, &'s [Node<Field<'s>>])>,
    name: &'s str,
    depth: usize,
    nodes: &mut usize,
    visiting: &mut Vec<&'s str>,
    resolved: &mut BTreeMap<String, ResolvedSchema>,
) -> Result<Type> {
    let (schema_span, fields) = raw_schemas[name];
    if let Some(existing) = resolved.get(name) {
        if depth.saturating_add(existing.depth) > MAX_SCHEMA_DEPTH {
            return Err(error(
                "E0201",
                schema_span,
                format!("schema `{name}` exceeds maximum nesting depth ({MAX_SCHEMA_DEPTH})"),
            ));
        }
        let next_nodes = nodes.saturating_add(existing.nodes);
        if next_nodes > MAX_SCHEMA_NODES {
            return Err(error(
                "E0201",
                schema_span,
                format!(
                    "schema `{name}` exceeds maximum expanded type-tree size ({MAX_SCHEMA_NODES})"
                ),
            ));
        }
        *nodes = next_nodes;
        return Ok(existing.ty.clone());
    }
    if depth > MAX_SCHEMA_DEPTH {
        return Err(error(
            "E0201",
            schema_span,
            format!("schema `{name}` exceeds maximum nesting depth ({MAX_SCHEMA_DEPTH})"),
        ));
    }
    if let Some(pos) = visiting.iter().position(|&v| v == name) {
        let mut chain: Vec<&str> = visiting[pos..].to_vec();
        chain.push(name);
        return Err(error(
            "E0201",
            schema_span,
            format!("cyclic schema reference: {}", chain.join(" -> ")),
        ));
    }
    visiting.push(name);
    let mut field_map = BTreeMap::new();
    for field in fields {
        let field_name = field.kind.name.kind;
        if field_map.contains_key(field_name) {
            return Err(error(
                "E0201",
                field.kind.name.span,
                format!("duplicate field `{field_name}` in schema `{name}`"),
            ));
        }
        let field_ty = resolve_schema_field_type(
            compiler,
            raw_schemas,
            &field.kind.ty,
            depth + 1,
            nodes,
            visiting,
            resolved,
        )?;
        field_map.insert(field_name.to_owned(), field_ty);
    }
    visiting.pop();
    let ty = Type::Schema(format!("@local/{name}"), field_map);
    let (schema_nodes, schema_depth) = type_tree_metrics(&ty);
    if depth.saturating_add(schema_depth) > MAX_SCHEMA_DEPTH {
        return Err(error(
            "E0201",
            schema_span,
            format!("schema `{name}` exceeds maximum nesting depth ({MAX_SCHEMA_DEPTH})"),
        ));
    }
    if schema_nodes > MAX_SCHEMA_NODES {
        return Err(error(
            "E0201",
            schema_span,
            format!("schema `{name}` exceeds maximum expanded type-tree size ({MAX_SCHEMA_NODES})"),
        ));
    }
    resolved.insert(
        name.to_owned(),
        ResolvedSchema {
            ty: ty.clone(),
            nodes: schema_nodes,
            depth: schema_depth,
        },
    );
    Ok(ty)
}

fn resolve_schema_field_type<'s>(
    compiler: &Compiler<'s>,
    raw_schemas: &BTreeMap<&'s str, (Span, &'s [Node<Field<'s>>])>,
    node: &TypeNode<'s>,
    depth: usize,
    nodes: &mut usize,
    visiting: &mut Vec<&'s str>,
    resolved: &mut BTreeMap<String, ResolvedSchema>,
) -> Result<Type> {
    *nodes += 1;
    if *nodes > MAX_SCHEMA_NODES {
        return Err(error(
            "E0201",
            node.span,
            format!("schema exceeds maximum expanded type-tree size ({MAX_SCHEMA_NODES})"),
        ));
    }
    if depth > MAX_SCHEMA_DEPTH {
        return Err(error(
            "E0201",
            node.span,
            format!("schema exceeds maximum nesting depth ({MAX_SCHEMA_DEPTH})"),
        ));
    }
    match &node.kind {
        TypeKind::Union(_) => Err(error(
            "E0201",
            node.span,
            "union types are not allowed inside user-defined schemas",
        )),
        TypeKind::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(resolve_schema_field_type(
                    compiler,
                    raw_schemas,
                    item,
                    depth + 1,
                    nodes,
                    visiting,
                    resolved,
                )?);
            }
            Ok(Type::Tuple(out))
        }
        TypeKind::Named { path, args } => {
            let name = path_text(path);
            match (name.as_str(), args.as_slice()) {
                ("List", [item]) => {
                    let TypeArgument::Type(item) = &item.kind else {
                        return Err(error("E0201", node.span, "expected type argument for List"));
                    };
                    let inner = resolve_schema_field_type(
                        compiler,
                        raw_schemas,
                        item,
                        depth + 1,
                        nodes,
                        visiting,
                        resolved,
                    )?;
                    Ok(Type::List(Box::new(inner)))
                }
                ("Optional" | "Maybe", [item]) => {
                    let TypeArgument::Type(item) = &item.kind else {
                        return Err(error(
                            "E0201",
                            node.span,
                            "expected type argument for Optional",
                        ));
                    };
                    let inner = resolve_schema_field_type(
                        compiler,
                        raw_schemas,
                        item,
                        depth + 1,
                        nodes,
                        visiting,
                        resolved,
                    )?;
                    if matches!(inner, Type::Optional(_)) {
                        return Err(error(
                            "E0201",
                            node.span,
                            "nested Optional<Optional<T>> is disallowed in user-defined schemas",
                        ));
                    }
                    Ok(Type::Optional(Box::new(inner)))
                }
                ("Bytes", []) => Err(error(
                    "E0201",
                    node.span,
                    "`Bytes` is disallowed in user-defined schemas",
                )),
                (
                    "Receipt" | "DecisionReceipt" | "Grant" | "Context" | "Group" | "Provider"
                    | "EntryHandle",
                    _,
                ) => Err(error(
                    "E0201",
                    node.span,
                    "authority handles are disallowed in user-defined schemas",
                )),
                (
                    "Bool" | "Int" | "Text" | "Duration" | "Timestamp" | "Uri" | "Identifier"
                    | "Principal" | "Digest" | "ArtifactRef",
                    [],
                ) => Ok(Type::scalar(&name)),
                (_, []) => {
                    if let Some((&key, _)) = raw_schemas.get_key_value(name.as_str()) {
                        return resolve_user_schema(
                            compiler,
                            raw_schemas,
                            key,
                            depth + 1,
                            nodes,
                            visiting,
                            resolved,
                        );
                    }
                    if let Some((alias, member)) = name.split_once('.')
                        && let Some(pkg) = compiler.imports.get(alias)
                        && let Some(ty) = catalog::domain(pkg, member)
                    {
                        if !ty.bindable() || ty.contains_entry_handle() || ty.contains_union() {
                            return Err(error(
                                "E0201",
                                node.span,
                                "authority handles and unions are disallowed in user-defined schemas",
                            ));
                        }
                        return Ok(ty);
                    }
                    Err(error(
                        "E0201",
                        node.span,
                        format!("unknown or unsupported schema field type `{name}`"),
                    ))
                }
                _ => Err(error(
                    "E0201",
                    node.span,
                    format!("unsupported type `{name}` in user-defined schema"),
                )),
            }
        }
    }
}

#[cfg(test)]
mod user_schema_tests {
    use std::collections::BTreeMap;

    use crate::compile_resolved;

    #[test]
    fn compiles_nested_user_defined_schemas_and_typed_projections() {
        let src = r#"afl 1

schema ResearchFinding {
  category: Text
  title: Text
  evidence_refs: List<Text>
  impact_minutes: Optional<Int>
}

schema ResearchReport {
  executive_summary: Text
  findings: List<ResearchFinding>
  recommendations: List<Text>
}

workflow research_probe {
  inputs {
    brief: Text
  }
  limits {
    max_wall: 10m
    max_active_wall: 10m
    max_cost_usd: 1
  }
  agent researcher {
    provider: env.codex_sol
    timeout: 5m
    read_only: true
    result_schema: ResearchReport
  }
  context ctx {
    include: [in.brief]
    max_tokens: 8000
    on_overflow: truncate_tail
  }
  step res = agent.run(
    agent: researcher
    context: ctx
    role: "Investigate CI bottlenecks."
  )
  outputs {
    summary: res.executive_summary
    findings: res.findings
    report: res
  }
}
"#;
        let compiled =
            compile_resolved("research_probe.afl", src, None, &BTreeMap::new(), None).unwrap();
        assert_eq!(compiled.ir.workflow_id, "research_probe");
        let call = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "call")
            .unwrap();
        assert_eq!(call.operands["result_type"]["kind"], "schema");
        assert_eq!(
            call.operands["result_type"]["value"][0],
            "@local/ResearchReport"
        );
    }

    #[test]
    fn rejects_cyclic_and_forbidden_user_defined_schemas() {
        let cyclic = r#"afl 1
schema A { b: B }
schema B { a: A }
workflow w {
  limits { max_wall: 1m, max_active_wall: 1m, max_cost_usd: 1 }
  outputs { ok: true }
}
"#;
        let err = compile_resolved("cyclic.afl", cyclic, None, &BTreeMap::new(), None).unwrap_err();
        assert!(
            err.diagnostics
                .iter()
                .any(|d| d.code == "E0201" && d.message.contains("cyclic")),
            "err={err:?}"
        );

        let nested_opt = r#"afl 1
schema BadOpt { x: Optional<Optional<Text>> }
workflow w {
  limits { max_wall: 1m, max_active_wall: 1m, max_cost_usd: 1 }
  outputs { ok: true }
}
"#;
        let err =
            compile_resolved("badopt.afl", nested_opt, None, &BTreeMap::new(), None).unwrap_err();
        assert!(
            err.diagnostics
                .iter()
                .any(|d| d.code == "E0201" && d.message.contains("Optional")),
            "err={err:?}"
        );

        let handle = r#"afl 1
schema BadHandle { r: Receipt<Text> }
workflow w {
  limits { max_wall: 1m, max_active_wall: 1m, max_cost_usd: 1 }
  outputs { ok: true }
}
"#;
        let err =
            compile_resolved("badhandle.afl", handle, None, &BTreeMap::new(), None).unwrap_err();
        assert!(
            err.diagnostics
                .iter()
                .any(|d| d.code == "E0201" && d.message.contains("authority")),
            "err={err:?}"
        );

        let unknown = r#"afl 1
schema ResearchReport { summary: Text }
workflow w {
  inputs { brief: Text }
  limits { max_wall: 2m, max_active_wall: 2m, max_cost_usd: 1 }
  agent a {
    provider: env.codex_sol
    timeout: 1m
    read_only: true
    result_schema: MissingSchema
  }
  context ctx { include: [in.brief], max_tokens: 1000, on_overflow: fail }
  step s = agent.run(agent: a, context: ctx, role: "r")
  outputs { s: s }
}
"#;
        let err =
            compile_resolved("unknown.afl", unknown, None, &BTreeMap::new(), None).unwrap_err();
        assert!(
            err.diagnostics
                .iter()
                .any(|d| d.code == "E0201" && d.message.contains("ResearchReport")),
            "err={err:?}"
        );
    }

    #[test]
    fn cached_schema_doubling_enforces_size_and_depth_bounds() {
        let doubling = r#"afl 1
schema S0 { a: Text, b: Text, c: Text, d: Text }
schema S1 { x: S0, y: S0 }
schema S2 { x: S1, y: S1 }
schema S3 { x: S2, y: S2 }
schema S4 { x: S3, y: S3 }
schema S5 { x: S4, y: S4 }
schema S6 { x: S5, y: S5 }
workflow w {
  limits { max_wall: 1m, max_active_wall: 1m, max_cost_usd: 1 }
  outputs { ok: true }
}
"#;
        let err =
            compile_resolved("doubling.afl", doubling, None, &BTreeMap::new(), None).unwrap_err();
        assert!(
            err.diagnostics.iter().any(|d| d.code == "E0201"
                && (d.message.contains("maximum expanded type-tree size")
                    || d.message.contains("maximum nesting depth"))),
            "err={err:?}"
        );
    }
}
