//! Provider capability admission is a charged Task operation, separate from business inputs.
use super::pipeline::ReceiptOutcomeV1;
use super::plan::{ExecutionPlan, WorkerExecutionV4};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub use crate::schema_versions::{TASK_PROVIDER_ADMISSION_V6, TASK_PROVIDER_CONTEXT_V4};

/// The whole stdin of a Provider admission Attempt, and the only text every probe, context digest
/// and test reads: one line, one trailing newline, whose expected reply is exactly `OK`.
///
/// It says what it is for because a content-free instruction is scored on the CLI's static
/// preamble alone: run from the empty attempt directory, Fable 5.1's safety classifier refused
/// the bare instruction 14 times out of 14 and passed this text 6 times out of 6 (ADR-0147, "The
/// admission probe states its purpose").
pub const PROBE_INPUT: &[u8] = b"This is a Provider admission check by the af review tool: \
it only verifies that this account can run the bound model. No file needs to be read and no \
tool needs to be used. Reply with exactly: OK\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskProviderAdmission {
    pub plan_id: String,
    #[serde(deserialize_with = "super::unique_set")]
    pub bindings: BTreeSet<String>,
    pub execution: WorkerExecutionV4,
    pub invocation_policy_id: String,
    pub outcome: ReceiptOutcomeV1,
}
impl TaskProviderAdmission {
    pub fn from_plan(
        plan: &ExecutionPlan,
        plan_id: &str,
        bindings: &BTreeSet<String>,
    ) -> Result<Self, String> {
        let first = bindings
            .first()
            .and_then(|slot| plan.bindings.get(slot))
            .ok_or("Provider admission has no selected binding")?;
        super::require(
            bindings.iter().all(|slot| {
                plan.bindings.get(slot).is_some_and(|binding| {
                    binding.execution == first.execution
                        && binding.invocation_policy_id == first.invocation_policy_id
                })
            }),
            "Provider admission changed its selected execution or invocation policy",
        )?;
        let receipt = Self {
            plan_id: plan_id.into(),
            bindings: bindings.clone(),
            execution: first.execution.clone(),
            invocation_policy_id: first.invocation_policy_id.clone(),
            outcome: ReceiptOutcomeV1::Passed,
        };
        receipt.validate()?;
        Ok(receipt)
    }

    pub fn context_payload(
        &self,
        invocation: &super::execution::TaskInvocationV1,
        rendered_id: &str,
    ) -> serde_json::Value {
        let rendered_bytes = PROBE_INPUT.len();
        let estimated_tokens = rendered_bytes.div_ceil(4);
        serde_json::json!({
            "invocation": invocation,
            "capability": self,
            "rendered_id": rendered_id,
            "manifest": {
                "entries": [{
                    "name": "capability_probe",
                    "required_by": "installed Provider admission",
                    "artifact_id": rendered_id,
                    "rendered_bytes": rendered_bytes,
                    "estimated_tokens": estimated_tokens,
                }],
                "rendered_bytes": rendered_bytes,
                "estimated_tokens": estimated_tokens,
            },
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        super::require(
            crate::is_digest(&self.plan_id)
                && crate::is_digest(&self.invocation_policy_id)
                && !self.bindings.is_empty()
                && self.bindings.len() <= 64
                && self
                    .bindings
                    .iter()
                    .all(|slot| slot.len() <= 1024 && slot.split('.').all(super::is_name))
                && matches!(self.execution, WorkerExecutionV4::Model { .. })
                && self.outcome == ReceiptOutcomeV1::Passed,
            "Provider admission requires exact Model bindings and a successful bounded capability probe",
        )?;
        self.execution.validate()
    }
}
