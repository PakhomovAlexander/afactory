use std::collections::{BTreeMap, BTreeSet};

use afl_lang::Span;
use serde::Serialize;
use serde_json::{Value as Json, json};

use crate::{Location, Result, error};

/// The two incomparable authorities meet at VerifiedOp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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
            (Type::Record(a), Type::Record(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .all(|(k, ty)| b.get(k).is_some_and(|actual| ty.accepts(actual)))
            }
            (Type::Scalar(a), Type::Scalar(b)) if a == "Uri" && b == "@std/types@1.Url" => true,
            _ => self == provided,
        }
    }

    pub(crate) fn bindable(&self) -> bool {
        match self {
            Self::Scalar(name) => name != "Provider",
            Self::Empty => true,
            Self::List(ty) | Self::Optional(ty) => ty.bindable(),
            Self::Record(fields) | Self::Schema(_, fields) => fields.values().all(Self::bindable),
            Self::Tuple(items) | Self::Union(items) => items.iter().all(Self::bindable),
            Self::Group | Self::Receipt | Self::Context => false,
        }
    }

    pub(crate) fn fields(&self) -> Option<&BTreeMap<String, Type>> {
        match self {
            Self::Record(fields) | Self::Schema(_, fields) => Some(fields),
            _ => None,
        }
    }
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
    pub(crate) traps: bool,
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
            traps: false,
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

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(crate) struct Bound {
    pub active_ms: u64,
    pub wait_ms: u64,
    pub agent_attempts: u64,
}

impl Bound {
    pub fn add(self, rhs: Self, span: Span) -> Result<Self> {
        Self::checked(
            self.active_ms.checked_add(rhs.active_ms),
            self.wait_ms.checked_add(rhs.wait_ms),
            self.agent_attempts.checked_add(rhs.agent_attempts),
            span,
        )
    }

    pub fn multiply(self, count: u64, span: Span) -> Result<Self> {
        Self::checked(
            self.active_ms.checked_mul(count),
            self.wait_ms.checked_mul(count),
            self.agent_attempts.checked_mul(count),
            span,
        )
    }

    pub fn max(self, rhs: Self) -> Self {
        Self {
            active_ms: self.active_ms.max(rhs.active_ms),
            wait_ms: self.wait_ms.max(rhs.wait_ms),
            agent_attempts: self.agent_attempts.max(rhs.agent_attempts),
        }
    }

    fn checked(
        active: Option<u64>,
        wait: Option<u64>,
        agents: Option<u64>,
        span: Span,
    ) -> Result<Self> {
        match (active, wait, agents) {
            (Some(active_ms), Some(wait_ms), Some(agent_attempts)) => Ok(Self {
                active_ms,
                wait_ms,
                agent_attempts,
            }),
            _ => Err(error("E0701", span, "resource bound overflow")),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Scope {
    pub values: BTreeMap<String, Value>,
    pub pc: Trust,
    pub dependent_continuation: bool,
    pub spent: BTreeSet<String>,
    pub choices: BTreeMap<String, String>,
    pub loop_depth: usize,
    pub restrict_decisions: bool,
    pub pure: bool,
}

impl Scope {
    pub fn depend_on(&mut self, trust: Trust) {
        self.pc = self.pc.meet(trust);
        self.dependent_continuation = true;
    }
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            pc: Trust::Top,
            dependent_continuation: false,
            spent: BTreeSet::new(),
            choices: BTreeMap::new(),
            loop_depth: 0,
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

#[derive(Debug, Serialize)]
pub struct Ir {
    pub schema: &'static str,
    pub afl_version: u8,
    pub workflow_id: String,
    pub ir_digest: String,
    pub inputs: Vec<Json>,
    pub outputs: Vec<Json>,
    pub opcodes: Vec<Opcode>,
    pub edges: Vec<Edge>,
    pub opt_mode: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Opcode {
    pub path: String,
    pub op: &'static str,
    pub operands: Json,
}

#[derive(Debug, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Serialize)]
pub struct SourceMap {
    pub schema: &'static str,
    pub source_digest: String,
    pub ir_digest: String,
    pub spans: BTreeMap<String, Location>,
}
