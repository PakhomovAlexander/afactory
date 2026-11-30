//! Versioned contracts for fleet management, independent of cluster membership.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{NextAction, Readiness};

pub const CONFIG: &str = "af/infra-config@1";
pub const REQUEST: &str = "af/infra-request@1";
pub const JOURNAL: &str = "af/infra-journal@3";
pub const STATUS: &str = "af/infra-lifecycle@3";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: String,
    pub providers: Vec<Provider>,
    pub pools: Vec<Pool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Provider {
    pub name: String,
    pub kind: String,
    pub connection_ref: String,
    pub credential_ref: String,
    pub scope: ProviderScope,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProviderScope {
    pub provider_pool: String,
    pub exclusive: bool,
    #[serde(default)]
    pub nodes: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub name: String,
    pub provider: String,
    pub limits: Footprint,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Footprint {
    pub instances: u32,
    pub vcpu: u32,
    #[serde(rename = "ramGiB")]
    pub ram_gib: u32,
    #[serde(rename = "diskGiB")]
    pub disk_gib: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub schema: String,
    pub scope: String,
    pub command: Operation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Inspect {
        plan_id: Option<String>,
    },
    Setup {
        manifest: Option<Manifest>,
        provider: Option<String>,
    },
    Plan {
        pool: String,
        footprint: Footprint,
    },
    Release {
        allocation_id: String,
    },
    Apply {
        plan_id: String,
        setup_only: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consent {
    pub id: String,
    pub binding_revision: String,
    pub scope: String,
    pub planned_by: String,
    pub effect: Effect,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Effect {
    Setup {
        manifest: Manifest,
    },
    Allocate {
        pool: String,
        footprint: Footprint,
        capacity_revision: u64,
        advisory_node: String,
        broker_key: String,
    },
    AllocateBatch {
        pool: String,
        per_instance: Footprint,
        total: Footprint,
        capacity_revision: u64,
        children: Vec<ChildPlan>,
    },
    Release {
        allocation_id: String,
        vm: Vm,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildPlan {
    pub allocation_id: String,
    pub broker_key: String,
    pub advisory_node: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vm {
    pub vmid: u64,
    pub name: String,
    pub node: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedFootprint {
    #[serde(deserialize_with = "Option::deserialize")]
    pub vcpus: Option<u32>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ram_gib: Option<u32>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ssd_gib: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationRecord {
    pub allocation_id: String,
    pub allocation_plan_id: String,
    pub binding_revision: String,
    pub lifecycle_owner: String,
    pub approved_by: String,
    pub broker_key: String,
    pub desired: Footprint,
    /// Per-dimension broker observations that disagree with the approved footprint.
    pub footprint_mismatch: ObservedFootprint,
    pub phase: Phase,
    #[serde(deserialize_with = "Option::deserialize")]
    pub vm: Option<Vm>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub release: Option<ReleaseRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    CreatePending,
    NeedsReview,
    Refused,
    Allocated,
    ReleasePending,
    Released,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRecord {
    pub plan_id: String,
    pub approved_by: String,
    pub shutdown_verified: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub retained_disk_gib: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub schema: String,
    pub scope: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub binding_revision: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub setup: Option<Consent>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub setup_approved_by: Option<String>,
    pub capacity_revision: u64,
    pub plans: BTreeMap<String, Consent>,
    pub allocations: BTreeMap<String, AllocationRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authority {
    pub inventory: bool,
    pub mutation: bool,
    pub preparation: bool,
    pub cluster_enrollment: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationView {
    #[serde(flatten)]
    pub record: AllocationRecord,
    pub accounted: Footprint,
    pub next_action: NextAction,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptVersion {
    HistoricalV1,
    CurrentV2,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub schema: String,
    pub scope: String,
    pub principal: String,
    pub binding_revision: String,
    pub manifest: Manifest,
    pub authority: Authority,
    pub allocation_readiness: Readiness,
    pub preparation: String,
    pub cluster_enrollment: String,
    pub unsupported: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub setup: Option<Consent>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub setup_approved_by: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub consent: Option<Consent>,
    pub receipt_version: ReceiptVersion,
    pub allocations: Vec<AllocationView>,
    pub reserved: Footprint,
    #[serde(deserialize_with = "Option::deserialize")]
    pub diagnostic: Option<String>,
    pub next_action: NextAction,
}
