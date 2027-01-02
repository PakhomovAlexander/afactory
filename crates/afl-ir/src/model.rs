use std::collections::{BTreeMap, BTreeSet};

use afl_lang::Span;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::{Location, Result, error};

/// The two incomparable authorities meet at VerifiedOp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Trust {
    Untrusted,
    TaskOutput,
    VerifiedOp,
    PolicyLiteral,
    HumanSigned,
    Top,
}

impl Trust {
    pub fn meet(self, other: Self) -> Self {
        use Trust::*;
        match (self, other) {
            (a, b) if a == b => a,
            (Top, b) | (b, Top) => b,
            (Untrusted, _) | (_, Untrusted) => Untrusted,
            (TaskOutput, _) | (_, TaskOutput) => TaskOutput,
            _ => VerifiedOp,
        }
    }

    pub fn satisfies(self, floor: Self) -> bool {
        self.meet(floor) == floor
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Untrusted => "Untrusted",
            Self::TaskOutput => "TaskOutput",
            Self::VerifiedOp => "VerifiedOp",
            Self::PolicyLiteral => "PolicyLiteral",
            Self::HumanSigned => "HumanSigned",
            Self::Top => "Top",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Type {
    Scalar(String),
    List(Box<Type>),
    Optional(Box<Type>),
    Tuple(Vec<Type>),
    Record(BTreeMap<String, Type>),
    Schema(String, BTreeMap<String, Type>),
    Union(Vec<Type>),
    Receipt,
    Grant,
    Context,
    Group,
    Empty,
}

impl Type {
    pub(crate) fn scalar(name: &str) -> Self {
        Self::Scalar(name.into())
    }

    pub(crate) fn list(item: Type) -> Self {
        Self::List(Box::new(item))
    }

    pub(crate) fn accepts(&self, provided: &Type) -> bool {
        match (self, provided) {
            (_, Type::Empty) => true,
            (lhs, Type::Union(variants)) => variants.iter().all(|variant| lhs.accepts(variant)),
            (Type::Union(variants), rhs) => variants.iter().any(|ty| ty.accepts(rhs)),
            (Type::List(a), Type::List(b)) | (Type::Optional(a), Type::Optional(b)) => a.accepts(b),
            (Type::Record(a), Type::Record(b)) | (Type::Schema(_, a), Type::Record(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .all(|(k, ty)| b.get(k).is_some_and(|actual| ty.accepts(actual)))
            }
            (Type::Scalar(a), Type::Scalar(b))
                if (a == "Uri" && b == "@std/types@1.Url")
                    || (a == "Text" && b == "Identifier")
                    || (a == "ArtifactRef"
                        && matches!(b.as_str(), "@af/git@1.RepoTree" | "@std/fs@1.DirRef")) =>
            {
                true
            }
            _ => self == provided,
        }
    }

    /// Resolve the overload and the type used to compare the left operand.
    pub fn within_operation(&self, allowlist: &Type) -> Option<(&'static str, Type)> {
        let Type::List(items) = allowlist else {
            return None;
        };
        if let Type::List(item) = self
            && items.accepts(item)
        {
            return Some(("within_subset", allowlist.clone()));
        }
        items.accepts(self).then(|| {
            let operation = if **items == Type::scalar("Uri") {
                "within_uri_prefix"
            } else {
                "within_member"
            };
            (operation, items.as_ref().clone())
        })
    }

    pub(crate) fn bindable(&self) -> bool {
        match self {
            Self::Scalar(name) => name != "Provider",
            Self::Empty => true,
            Self::List(ty) | Self::Optional(ty) => ty.bindable(),
            Self::Record(fields) | Self::Schema(_, fields) => fields.values().all(Self::bindable),
            Self::Tuple(items) | Self::Union(items) => items.iter().all(Self::bindable),
            Self::Group | Self::Receipt | Self::Grant | Self::Context => false,
        }
    }

    pub(crate) fn fields(&self) -> Option<&BTreeMap<String, Type>> {
        match self {
            Self::Record(fields) | Self::Schema(_, fields) => Some(fields),
            _ => None,
        }
    }

    pub(crate) fn contains_union(&self) -> bool {
        match self {
            Self::Union(_) => true,
            Self::List(item) | Self::Optional(item) => item.contains_union(),
            Self::Tuple(items) => items.iter().any(Self::contains_union),
            Self::Record(fields) | Self::Schema(_, fields) => {
                fields.values().any(Self::contains_union)
            }
            _ => false,
        }
    }

    pub(crate) fn contains_entry_handle(&self) -> bool {
        match self {
            Self::Scalar(name) => name == "EntryHandle",
            Self::List(item) | Self::Optional(item) => item.contains_entry_handle(),
            Self::Tuple(items) | Self::Union(items) => {
                items.iter().any(Self::contains_entry_handle)
            }
            Self::Record(fields) | Self::Schema(_, fields) => {
                fields.values().any(Self::contains_entry_handle)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum KeyProvenance {
    #[default]
    None,
    RunId,
    FrameKey {
        concurrent_depth: usize,
    },
    RunDisjoint {
        concurrent_depth: usize,
    },
    EntityDisjoint {
        concurrent_depth: usize,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct Value {
    pub ty: Type,
    pub trust: Trust,
    pub expression: Json,
    #[serde(skip)]
    pub(crate) fields: BTreeMap<String, Value>,
    #[serde(skip)]
    pub(crate) within: Option<String>,
    #[serde(skip)]
    pub(crate) range: Option<(i64, i64)>,
    #[serde(skip)]
    pub(crate) receipt: Option<String>,
    #[serde(skip)]
    pub(crate) grant: Option<String>,
    #[serde(skip)]
    pub(crate) traps: bool,
    #[serde(skip)]
    pub(crate) key_provenance: KeyProvenance,
    #[serde(skip)]
    pub(crate) escaped_entry_handle: bool,
    #[serde(skip)]
    pub(crate) context_has_filesystem: bool,
    #[serde(skip)]
    pub(crate) context_has_read_write: bool,
}

impl Value {
    pub(crate) fn new(ty: Type, trust: Trust, expression: Json) -> Self {
        Self {
            ty,
            trust,
            expression,
            fields: BTreeMap::new(),
            within: None,
            range: None,
            receipt: None,
            grant: None,
            traps: false,
            key_provenance: KeyProvenance::None,
            escaped_entry_handle: false,
            context_has_filesystem: false,
            context_has_read_write: false,
        }
    }

    pub(crate) fn mark_escaped_entry_handles(&mut self) {
        if self.ty.contains_entry_handle() {
            self.escaped_entry_handle = true;
        }
        for field in self.fields.values_mut() {
            field.mark_escaped_entry_handles();
        }
    }

    pub(crate) fn record(fields: BTreeMap<String, Value>) -> Self {
        let ty = Type::Record(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), value.ty.clone()))
                .collect(),
        );
        let trust = fields
            .values()
            .fold(Trust::Top, |trust, value| trust.meet(value.trust));
        let expression = json!({"record": fields.iter().map(|(name, value)| (name, &value.expression)).collect::<BTreeMap<_, _>>()});
        let mut value = Self::new(ty, trust, expression);
        value.traps = fields.values().any(|value| value.traps);
        value.escaped_entry_handle = fields.values().any(|value| value.escaped_entry_handle);
        value.fields = fields;
        value
    }

    pub(crate) fn reference(mut self, path: &str) -> Self {
        self.expression = json!({"ref": path});
        self.traps = false;
        self.fields = self
            .fields
            .into_iter()
            .map(|(key, value)| {
                let value = value.reference(&format!("{path}.{key}"));
                (key, value)
            })
            .collect();
        self
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(crate) struct Bound {
    pub active_ms: u64,
    pub wait_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub child_admission_wait_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub child_suspended_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub parent_slot_reacquire_wait_ms: u64,
    pub agent_attempts: u64,
    #[serde(skip)]
    pub steps: u64,
    #[serde(skip)]
    pub max_subrun_depth: u8,
}

impl Bound {
    pub fn add(self, rhs: Self, span: Span) -> Result<Self> {
        Self::checked(
            self.active_ms.checked_add(rhs.active_ms),
            self.wait_ms.checked_add(rhs.wait_ms),
            self.child_admission_wait_ms
                .checked_add(rhs.child_admission_wait_ms),
            self.child_suspended_ms.checked_add(rhs.child_suspended_ms),
            self.parent_slot_reacquire_wait_ms
                .checked_add(rhs.parent_slot_reacquire_wait_ms),
            self.agent_attempts.checked_add(rhs.agent_attempts),
            self.steps.checked_add(rhs.steps),
            self.max_subrun_depth.max(rhs.max_subrun_depth),
            span,
        )
    }

    pub fn multiply(self, count: u64, span: Span) -> Result<Self> {
        Self::checked(
            self.active_ms.checked_mul(count),
            self.wait_ms.checked_mul(count),
            self.child_admission_wait_ms.checked_mul(count),
            self.child_suspended_ms.checked_mul(count),
            self.parent_slot_reacquire_wait_ms.checked_mul(count),
            self.agent_attempts.checked_mul(count),
            self.steps.checked_mul(count),
            if count == 0 { 0 } else { self.max_subrun_depth },
            span,
        )
    }

    pub fn max(self, rhs: Self) -> Self {
        Self {
            active_ms: self.active_ms.max(rhs.active_ms),
            wait_ms: self.wait_ms.max(rhs.wait_ms),
            child_admission_wait_ms: self
                .child_admission_wait_ms
                .max(rhs.child_admission_wait_ms),
            child_suspended_ms: self.child_suspended_ms.max(rhs.child_suspended_ms),
            parent_slot_reacquire_wait_ms: self
                .parent_slot_reacquire_wait_ms
                .max(rhs.parent_slot_reacquire_wait_ms),
            agent_attempts: self.agent_attempts.max(rhs.agent_attempts),
            steps: self.steps.max(rhs.steps),
            max_subrun_depth: self.max_subrun_depth.max(rhs.max_subrun_depth),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn checked(
        active: Option<u64>,
        wait: Option<u64>,
        child_admission_wait: Option<u64>,
        child_suspended: Option<u64>,
        parent_slot_reacquire_wait: Option<u64>,
        agents: Option<u64>,
        steps: Option<u64>,
        max_subrun_depth: u8,
        span: Span,
    ) -> Result<Self> {
        match (
            active,
            wait,
            child_admission_wait,
            child_suspended,
            parent_slot_reacquire_wait,
            agents,
            steps,
        ) {
            (
                Some(active_ms),
                Some(wait_ms),
                Some(child_admission_wait_ms),
                Some(child_suspended_ms),
                Some(parent_slot_reacquire_wait_ms),
                Some(agent_attempts),
                Some(steps),
            ) => Ok(Self {
                active_ms,
                wait_ms,
                child_admission_wait_ms,
                child_suspended_ms,
                parent_slot_reacquire_wait_ms,
                agent_attempts,
                steps,
                max_subrun_depth,
            }),
            _ => Err(error("E0701", span, "resource bound overflow")),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Scope {
    pub values: BTreeMap<String, Value>,
    pub memories: BTreeMap<String, crate::memory::MemoryBinding>,
    pub grants: BTreeMap<String, crate::grant::GrantBinding>,
    pub obligations: BTreeSet<String>,
    pub memory_accesses: Vec<crate::memory::MemoryAccess>,
    pub hook_accesses: Vec<Vec<crate::memory::MemoryAccess>>,
    pub deferred_outbox: bool,
    pub concurrent_depth: usize,
    pub optional_arm: bool,
    pub pc: Trust,
    pub dependent_continuation: bool,
    pub spent: BTreeSet<String>,
    pub choices: BTreeMap<String, String>,
    pub loop_depth: usize,
    pub back_edge: Option<(Trust, Trust)>,
    pub restrict_decisions: bool,
    pub pure: bool,
}

impl Scope {
    pub fn depend_on(&mut self, trust: Trust) {
        self.pc = self.pc.meet(trust);
        self.dependent_continuation = true;
    }

    pub fn join_back_edge(&mut self, pc: Trust, state: Trust) {
        self.back_edge = Some(
            self.back_edge
                .map_or((pc, state), |(prior_pc, prior_state)| {
                    (prior_pc.meet(pc), prior_state.meet(state))
                }),
        );
    }
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            memories: BTreeMap::new(),
            grants: BTreeMap::new(),
            obligations: BTreeSet::new(),
            memory_accesses: Vec::new(),
            hook_accesses: Vec::new(),
            deferred_outbox: false,
            concurrent_depth: 0,
            optional_arm: false,
            pc: Trust::Top,
            dependent_continuation: false,
            spent: BTreeSet::new(),
            choices: BTreeMap::new(),
            loop_depth: 0,
            back_edge: None,
            restrict_decisions: false,
            pure: false,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Compilation {
    pub ir: Ir,
    pub source_map: SourceMap,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ir {
    pub schema: String,
    pub afl_version: u8,
    #[serde(
        default,
        deserialize_with = "present_tool_contract",
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_contract: Option<String>,
    pub workflow_id: String,
    pub ir_digest: String,
    pub inputs: Vec<Json>,
    pub outputs: Vec<Json>,
    pub opcodes: Vec<Opcode>,
    pub edges: Vec<Edge>,
    pub opt_mode: String,
}

fn present_tool_contract<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Opcode {
    pub path: String,
    pub op: String,
    pub operands: Json,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub from: String,
    pub to: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceMap {
    pub schema: String,
    pub source_digest: String,
    pub ir_digest: String,
    pub spans: BTreeMap<String, Location>,
}

impl SourceMap {
    pub fn file(&self) -> Option<&str> {
        self.spans
            .values()
            .next()
            .map(|location| location.file.as_str())
    }
}

impl Opcode {
    /// A named AFL step, including lowered inline approval and parallel arms.
    pub fn is_step(&self) -> bool {
        !self
            .path
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with('$'))
            && matches!(
                self.op.as_str(),
                "call"
                    | "decide"
                    | "grant"
                    | "parallel"
                    | "branch"
                    | "match"
                    | "revise"
                    | "for"
                    | "for_each"
                    | "subflow"
            )
    }
}

impl Ir {
    /// Hash the typed envelope with an empty digest slot.
    pub(crate) fn compute_digest(&mut self) -> String {
        let previous = std::mem::take(&mut self.ir_digest);
        let digest = crate::digest(&serde_json::to_vec(self).expect("IR serializes"));
        self.ir_digest = previous;
        digest
    }

    /// Inspect an offline identity IR transport without granting execution authority.
    pub fn parse_identity(source: &str) -> std::result::Result<Self, String> {
        let mut ir: Self = serde_json::from_str(source).map_err(|error| error.to_string())?;
        ir.check_identity()?;
        Ok(ir)
    }

    pub fn check_identity(&mut self) -> std::result::Result<(), String> {
        if self.schema != "afl/ir@7" || self.afl_version != 1 || self.opt_mode != "none" {
            return Err("expected afl/ir@7 in identity mode".into());
        }
        if self
            .tool_contract
            .as_deref()
            .is_some_and(|contract| contract != crate::tools::CONTRACT)
        {
            return Err("tools.contract_mismatch: unsupported IR tool contract".into());
        }
        if self.inputs.iter().any(|field| {
            !closed_fields(field, &["name", "type", "range", "within", "default"])
                || !field["name"].is_string()
                || !field["type"].is_object()
                || !(field["range"].is_null() || field["range"].is_array())
                || !(field["within"].is_null() || field["within"].is_string())
                || !(field["default"].is_null() || field["default"].is_object())
        }) || self.outputs.iter().any(|field| {
            !closed_fields(field, &["name", "value"])
                || !field["name"].is_string()
                || !field["value"].is_object()
        }) {
            return Err("invalid IR input or output declaration".into());
        }
        if self.opcodes.iter().any(|opcode| {
            !IDENTITY_OPCODES.contains(&opcode.op.as_str())
                || !(opcode.operands.is_object() || opcode.operands.is_array())
        }) {
            return Err("invalid RC1 opcode".into());
        }
        if self
            .opcodes
            .iter()
            .any(|opcode| opcode.op == "monitor" && !monitor_operands(&opcode.operands))
        {
            return Err("invalid monitor operands".into());
        }
        if self.tool_contract.is_none()
            && self.opcodes.iter().any(|opcode| {
                opcode.op == "call"
                    && ["accepts", "tools"].iter().any(|field| {
                        opcode.operands[field]
                            .as_array()
                            .is_some_and(|ids| !ids.is_empty())
                    })
            })
        {
            return Err(
                "tools.contract_required: tool authority in IR requires afl.tools/1".into(),
            );
        }
        if self.opcodes.iter().any(|opcode| {
            opcode.op == "call" && !call_operands(&opcode.operands, self.tool_contract.as_deref())
        }) {
            return Err("invalid call operands".into());
        }
        let digest = self.compute_digest();
        if self.ir_digest != digest {
            return Err("IR digest does not match the document".into());
        }
        Ok(())
    }

    pub fn check_policy_integer(&self, key: &str, value: i64) -> std::result::Result<(), String> {
        let bounds = self
            .opcodes
            .iter()
            .filter(|opcode| opcode.op == "policy")
            .filter_map(|opcode| opcode.operands.as_array())
            .flatten()
            .filter(|field| field["name"] == key)
            .filter_map(|field| Some((field["range"][0].as_i64()?, field["range"][1].as_i64()?)));
        for (min, max) in bounds {
            if !(min..=max).contains(&value) {
                return Err(format!("policy.{key} must be in {min}..={max}"));
            }
        }
        Ok(())
    }
}

const IDENTITY_OPCODES: &[&str] = &[
    "policy",
    "limits",
    "memory",
    "outputs",
    "context",
    "monitor",
    "let",
    "require",
    "escalate",
    "decide",
    "call",
    "subflow",
    "branch",
    "match",
    "cleanup",
    "hook",
    "parallel",
    "revise",
    "for",
    "for_each",
    "emit",
    "yield",
    "continue",
    "break",
    "abort",
    "grant",
    "obligation",
];

fn monitor_operands(value: &Json) -> bool {
    const FIELDS: &[&str] = &[
        "name",
        "mode",
        "every_ms",
        "max_events",
        "max_events_upper",
        "max_polls",
        "max_polls_upper",
        "watch",
        "event_binding",
        "handler_path",
        "until",
        "until_uses_event",
        "on_exhaust",
    ];
    let Some(operands) = value.as_object() else {
        return false;
    };
    let grant = operands.get("grant");
    operands.len() == FIELDS.len() + usize::from(grant.is_some())
        && FIELDS.iter().all(|field| operands.contains_key(*field))
        && matches!(value["mode"].as_str(), Some("on_diff" | "on_tick"))
        && value["every_ms"].as_u64().is_some_and(|ms| ms > 0)
        && grant.is_none_or(|grant| {
            closed_fields(
                grant,
                &[
                    "name",
                    "authority",
                    "scope",
                    "targets",
                    "max_sends",
                    "expires_ms",
                ],
            ) && grant["name"].is_string()
                && grant["authority"].is_string()
                && grant["scope"].is_object()
                && grant["targets"].as_array().is_some_and(|targets| {
                    !targets.is_empty() && targets.iter().all(Json::is_string)
                })
                && grant["max_sends"].as_u64().is_some_and(|n| n > 0)
                && grant["expires_ms"].as_u64().is_some_and(|ms| ms > 0)
        })
}

fn call_operands(value: &Json, contract: Option<&str>) -> bool {
    let Some(operands) = value.as_object() else {
        return false;
    };
    if value["operation"] == "@std/agent@1.run@1" {
        if !crate::tools::validate_ir_call(value, contract) {
            return false;
        }
    } else if operands.contains_key("accepts") || operands.contains_key("tools") {
        return false;
    }
    match operands.get("workspace_access") {
        None => true,
        Some(ws) => {
            operands.get("operation").and_then(Json::as_str) == Some("@std/agent@1.run@1")
                && match ws.as_str() {
                    Some("readonly") => {
                        operands.get("read_only").and_then(Json::as_bool) == Some(true)
                    }
                    Some("readwrite") => {
                        operands.get("read_only").and_then(Json::as_bool) == Some(false)
                    }
                    _ => false,
                }
        }
    }
}

fn closed_fields(value: &Json, fields: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field))
    })
}

#[cfg(test)]
mod identity_schema_tests {
    use super::*;

    #[test]
    fn opcode_enum_matches_identity_reader() {
        let schema: Json = serde_json::from_str(include_str!("../../../schemas/afl-ir-v7.json"))
            .expect("identity IR schema parses");
        let variants = schema["$defs"]["Opcode"]["properties"]["op"]["enum"]
            .as_array()
            .expect("closed opcode enum");
        assert_eq!(
            variants,
            &IDENTITY_OPCODES
                .iter()
                .map(|op| Json::from(*op))
                .collect::<Vec<_>>()
        );
    }
}
