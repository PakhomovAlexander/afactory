//! Clock sample shared by admission, monitors and suspend waits.

use serde::{Deserialize, Serialize};

/// Calibrated conservative UTC bounds and a sleep-aware boot reading.
/// The host must attest that the boot clock and configured slew bound are usable.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockEvidence {
    pub boot_id: String,
    pub boot_ms: u64,
    pub utc_upper_ms: i64,
    pub utc_lower_ms: i64,
}
