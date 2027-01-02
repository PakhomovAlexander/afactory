//! Check migration IRs against the existing pin preimages.

use std::path::PathBuf;

use afl_ir::Ir;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{approval::encoding::hash, publication};

use super::MigrationError;

/// Local AFL pin locator. Its serialized fields define the existing pin identity.
#[derive(PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalPin {
    pub schema: String,
    pub source: PathBuf,
    pub env: PathBuf,
    pub trust: PathBuf,
    pub policy: Option<PathBuf>,
    pub source_digest: String,
    pub ir_digest: String,
    pub closure_digest: String,
    pub environment_digest: String,
    pub trust_digest: String,
    pub trust_document_digest: String,
    pub policy_digest: Option<String>,
}

pub(crate) fn check_pin(pin: &str, bytes: &[u8], ir: &Ir) -> super::Result<()> {
    let invalid = || MigrationError::PinIncompatible(format!("program differs from pin {pin}"));
    let encoded = serde_json::to_vec(ir).map_err(|_| invalid())?;
    Ir::parse_identity(std::str::from_utf8(&encoded).map_err(|_| invalid())?)
        .map_err(|_| invalid())?;

    let matches = if let Ok(public) = serde_json::from_slice::<publication::Pin>(bytes) {
        public.digest().is_ok_and(|digest| digest == pin) && public.ir_digest == hash(&encoded)
    } else if let Ok(local) = serde_json::from_slice::<LocalPin>(bytes) {
        local.schema == "afl/pin@1" && hash(bytes) == pin && local.ir_digest == ir.ir_digest
    } else {
        let value: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        hash(bytes) == pin
            && match value["schema"].as_str() {
                Some("afl/structural-run@1") => value["ir_digest"] == ir.ir_digest,
                Some("afl/execution-pin@1") => value["ir"] == ir.ir_digest,
                _ => false,
            }
    };
    if !matches {
        return Err(invalid());
    }
    crate::reducer::check_cleanup_placement(ir)
        .map_err(|error| MigrationError::PinIncompatible(error.to_string()))?;
    crate::reducer::check_supported_budget_threshold(ir)
        .map_err(|error| MigrationError::PinIncompatible(error.to_string()))
}

pub(super) fn check_target_trust(
    bytes: &[u8],
    run: &crate::approval::RunContext,
) -> super::Result<()> {
    let matches = if let Ok(public) = serde_json::from_slice::<publication::Pin>(bytes) {
        public.trust_digest == run.trust_digest && public.trust_serial == run.trust_serial
    } else if let Ok(local) = serde_json::from_slice::<LocalPin>(bytes) {
        local.trust_digest == run.trust_digest
    } else {
        let value: Value = serde_json::from_slice(bytes).unwrap_or_default();
        value["schema"] == "afl/execution-pin@1"
            && value["trust"] == run.trust_digest
            && value["serial"] == run.trust_serial
            && value["run"] == run.run_id
            && value["repository"] == run.repository
            && value["requester"] == run.on_behalf_of
            && value["starter"] == run.started_by
            && crate::approval::encoding::canonical(&value["inputs"])
                .is_ok_and(|inputs| hash(&inputs) == run.inputs_digest)
    };
    if !matches {
        return Err(MigrationError::InvalidTargetAdmission(
            "target pin trust or run binding".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn original_pin_preimage_binds_ir_body_and_digest() {
        let mut ir: Ir = serde_json::from_value(json!({
            "schema": "afl/ir@7", "afl_version": 1, "workflow_id": "example",
            "ir_digest": "", "inputs": [], "outputs": [], "edges": [],
            "opcodes": [{"path": "first", "op": "let", "operands": {}}],
            "opt_mode": "none"
        }))
        .unwrap();
        ir.ir_digest = hash(&serde_json::to_vec(&ir).unwrap());
        let pin = publication::Pin {
            source_digest: hash(b"source"),
            ir_digest: hash(&serde_json::to_vec(&ir).unwrap()),
            env_digest: hash(b"environment"),
            lock_digest: hash(b"lock"),
            trust_digest: hash(b"trust"),
            trust_serial: 1,
        };
        let bytes = serde_json::to_vec(&pin).unwrap();
        let id = pin.digest().unwrap();
        check_pin(&id, &bytes, &ir).unwrap();

        ir.opcodes[0].path = "different".into();
        assert!(matches!(
            check_pin(&id, &bytes, &ir),
            Err(MigrationError::PinIncompatible(_))
        ));
        ir.ir_digest.clear();
        ir.ir_digest = hash(&serde_json::to_vec(&ir).unwrap());
        assert!(matches!(
            check_pin(&id, &bytes, &ir),
            Err(MigrationError::PinIncompatible(_))
        ));
    }

    #[test]
    fn a_pinned_program_with_a_misplaced_cleanup_is_refused() {
        for (container, refused) in [("branch", false), ("for_each", true)] {
            let mut ir: Ir = serde_json::from_value(json!({
                "schema": "afl/ir@7", "afl_version": 1, "workflow_id": "example",
                "ir_digest": "", "inputs": [], "outputs": [], "edges": [],
                "opcodes": [
                    {"path": "outer", "op": container, "operands": {}},
                    {"path": "outer/last", "op": "cleanup", "operands": {}}
                ],
                "opt_mode": "none"
            }))
            .unwrap();
            ir.ir_digest = hash(&serde_json::to_vec(&ir).unwrap());
            let bytes = serde_json::to_vec(&json!({
                "schema": "afl/structural-run@1", "ir_digest": ir.ir_digest
            }))
            .unwrap();
            let result = check_pin(&hash(&bytes), &bytes, &ir);
            assert_eq!(result.is_err(), refused, "{container}: {result:?}");
            if let Err(error) = result {
                assert!(error.to_string().contains("cleanup"), "{error}");
            }
        }
    }

    #[test]
    fn a_pinned_program_with_on_budget_threshold_is_refused() {
        for (label, opcode, refused) in [
            (
                "on_budget_threshold hook",
                json!({"path": "h", "op": "hook", "operands": {"event": "on_budget_threshold"}}),
                true,
            ),
            (
                "$budget_pause decide",
                json!({"path": "example/$budget_pause", "op": "decide", "operands": {}}),
                true,
            ),
            (
                "on_step_start hook",
                json!({"path": "h", "op": "hook", "operands": {"event": "on_step_start"}}),
                false,
            ),
        ] {
            let mut ir: Ir = serde_json::from_value(json!({
                "schema": "afl/ir@7", "afl_version": 1, "workflow_id": "example",
                "ir_digest": "", "inputs": [], "outputs": [], "edges": [],
                "opcodes": [opcode],
                "opt_mode": "none"
            }))
            .unwrap();
            ir.ir_digest = hash(&serde_json::to_vec(&ir).unwrap());
            let bytes = serde_json::to_vec(&json!({
                "schema": "afl/structural-run@1", "ir_digest": ir.ir_digest
            }))
            .unwrap();
            let result = check_pin(&hash(&bytes), &bytes, &ir);
            assert_eq!(result.is_err(), refused, "{label}: {result:?}");
            if let Err(error) = result {
                assert!(
                    error.to_string().contains("on_budget_threshold"),
                    "{label}: {error}"
                );
            }
        }
    }
}
