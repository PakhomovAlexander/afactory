//! Admission and replay of a direct Task's authorized Gate Decision.

use af_contracts::task::{
    gate_decision::{GateChoice, TaskGateDecidedV1},
    pipeline::{ReceiptOutcomeV1, TaskOperatorV1},
    verification::{TASK_CHECK_RECEIPT_V2, TaskCheckReceiptV2},
};
use af_graph::task::CompiledOperator;

use super::*;

impl TaskProjection {
    pub(super) fn gate_rejected(&self) -> bool {
        self.gate_decision
            .as_ref()
            .is_some_and(|decision| decision.choice == GateChoice::Reject)
    }

    pub(super) fn apply_gate_decision(
        &mut self,
        cas: &Cas,
        event: &RunEvent,
        decision: &TaskGateDecidedV1,
    ) -> Result<(), StoreError> {
        decision.validate().map_err(conflict)?;
        let time = self.lease_time(&decision.writer, decision.epoch, decision.now_unix_ms);
        self.check_lease_of(&decision.writer, decision.epoch, decision.now_unix_ms)?;
        if time < self.last_time
            || event.sequence != self.next_sequence
            || event.artifact_refs != [decision.receipt_id.as_str()]
            || decision.decision_id != self.task_id
            || self.gate_decision.is_some()
            || !self.admitted
            || self.phase
                != (TaskPhaseV1::Waiting {
                    reason: TaskWaitingReasonV1::NeedsHuman,
                })
            || self.resume_phase != Some(TaskPhaseV1::Running {})
        {
            return Err(conflict(
                "Gate Decision differs from the Task's pending wait",
            ));
        }
        let execution = self
            .execution
            .as_ref()
            .ok_or_else(|| conflict("Missing Gate execution"))?;
        let mut gates = execution.graph.nodes.iter().filter(|(_, node)| {
            matches!(&node.operator, CompiledOperator::Primitive {
                operator: TaskOperatorV1::Check { checks, remote_checks }, ..
            } if !checks.is_empty() && remote_checks.is_empty())
        });
        let (gate, _) = gates.next().ok_or_else(|| conflict("Missing local Gate"))?;
        let exact_receipt = execution
            .outputs
            .get(gate)
            .and_then(|(_, output)| output.outputs.get("result"))
            .is_some_and(|result| result.artifact_ids == [decision.receipt_id.as_str()]);
        if gates.next().is_some() || !exact_receipt {
            return Err(conflict(
                "Gate Decision does not name the exact selected Gate receipt",
            ));
        }
        let receipt: TaskCheckReceiptV2 =
            payload(cas, &decision.receipt_id, TASK_CHECK_RECEIPT_V2)?;
        if self.plan_id.as_ref() != Some(&receipt.plan_id)
            || (decision.choice == GateChoice::Accept
                && receipt.outcome != ReceiptOutcomeV1::Passed)
        {
            return Err(conflict("Gate Decision cannot approve this receipt"));
        }
        if decision.choice == GateChoice::Accept {
            self.check_approval(cas, time)?;
            self.phase = TaskPhaseV1::Running {};
            self.resume_phase = None;
            self.lifecycle_episode += 1;
        }
        self.gate_decision = Some(decision.clone());
        self.last_time = time;
        self.next_sequence = event.sequence + 1;
        Ok(())
    }
}

impl EventStore {
    /// Apply the exact answer supplied by the cluster's authorized Decision transaction.
    pub fn record_direct_gate_decision(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        decision_id: &str,
        receipt_id: &str,
        choice: GateChoice,
        authority: &dyn TaskAuthority,
    ) -> Result<(), StoreError> {
        let mut state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        let time = state.lease_time(&lease.writer, lease.epoch, now()?);
        if choice == GateChoice::Accept {
            self.current_task_plan(cas, &state, authority, time)?;
        }
        let decision = TaskGateDecidedV1 {
            writer: lease.writer.clone(),
            epoch: lease.epoch,
            now_unix_ms: time,
            decision_id: decision_id.into(),
            receipt_id: receipt_id.into(),
            choice,
        };
        let run_id = task_run_id(&lease.task_id)?;
        let first = state.next_sequence;
        let payload = serde_json::to_value(&decision)?;
        let event_type = EventType::TaskGateDecidedV1;
        let mut event = NewEvent::new(event_type, payload.clone());
        event.artifact_refs.push(receipt_id.into());
        state.apply_gate_decision(
            cas,
            &RunEvent {
                run_id: run_id.clone(),
                event_id: super::super::derive_event_id(&run_id, first as i64),
                sequence: first,
                event_type,
                occurred_at: event.occurred_at.clone(),
                node_id: None,
                attempt_id: None,
                causation_id: None,
                correlation_id: None,
                artifact_refs: event.artifact_refs.clone(),
                payload: payload.clone(),
            },
            &decision,
        )?;
        let permit = WritePermit {
            run_id: run_id.clone(),
            first,
            payloads: vec![payload],
            event_type,
            valid_until: None,
            review_prefix: None,
            bound_tasks: Vec::new(),
        };
        self.append_batch_observed(&run_id, cas, &[event], Some(&permit), Some(&state))?;
        Ok(())
    }
}
