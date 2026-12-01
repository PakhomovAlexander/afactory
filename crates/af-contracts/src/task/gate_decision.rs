//! The authorized Decision on the exact Gate receipt of a direct Task.

use serde::{Deserialize, Serialize};

use super::{is_name, require, safe_number};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateChoice {
    Accept,
    Reject,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskGateDecidedV1 {
    pub writer: String,
    pub epoch: u64,
    pub now_unix_ms: u64,
    pub decision_id: String,
    pub receipt_id: String,
    pub choice: GateChoice,
}

impl TaskGateDecidedV1 {
    pub fn validate(&self) -> Result<(), String> {
        require(
            is_name(&self.writer)
                && self.epoch > 0
                && safe_number(self.epoch)
                && self.now_unix_ms > 0
                && safe_number(self.now_unix_ms)
                && is_name(&self.decision_id)
                && crate::is_digest(&self.receipt_id),
            "A Gate Decision requires a valid lease, Decision ID and receipt digest",
        )
    }
}
