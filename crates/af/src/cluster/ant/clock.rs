use std::{
    process::Command,
    time::{Duration, Instant},
};

use af_process::{ExitPolicy, run_supervised_captured_bounded, sanitized_path};
use af_scenario::runtime::now;
use serde::{Deserialize, Serialize};

use super::Failure;

const MAX_ERROR_MS: u64 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct Proof {
    pub earliest_unix_ms: u64,
    pub latest_unix_ms: u64,
}

impl Proof {
    pub fn valid(self) -> bool {
        self.earliest_unix_ms > 0
            && self
                .latest_unix_ms
                .checked_sub(self.earliest_unix_ms)
                .is_some_and(|width| width <= 2 * MAX_ERROR_MS)
    }
}

pub(super) fn sample() -> Result<Proof, Failure> {
    let time = || now().map_err(|_| Failure::ClockUncertain);
    let start = Instant::now();
    let before = time()?;
    let mut command = Command::new("chronyc");
    command
        .env_clear()
        .env("PATH", sanitized_path())
        .args(["-n", "-c", "tracking"]);
    let result = run_supervised_captured_bounded(
        &mut command,
        None,
        Duration::from_secs(1),
        ExitPolicy::KillProcessGroup,
        None,
        2048,
    );
    let after = time()?;
    let elapsed = start.elapsed().as_millis() as u64;
    if result.truncation.is_truncated()
        || !result.status.is_ok_and(|s| s.success())
        || after
            .checked_sub(before)
            .is_none_or(|wall| wall.abs_diff(elapsed) > 10)
    {
        return Err(Failure::ClockUncertain);
    }
    let output = std::str::from_utf8(&result.stdout).map_err(|_| Failure::ClockUncertain)?;
    tracking(output, after, elapsed).ok_or(Failure::ClockUncertain)
}

fn tracking(csv: &str, now_ms: u64, elapsed_ms: u64) -> Option<Proof> {
    let fields: Vec<_> = csv.trim_end().split(',').collect();
    let [
        reference,
        _,
        stratum,
        sampled,
        correction,
        _,
        _,
        _,
        _,
        _,
        delay,
        dispersion,
        _,
        "Normal",
    ] = fields.as_slice()
    else {
        return None;
    };
    let sampled = sampled.parse::<f64>().ok()?;
    let stratum = stratum.parse::<u8>().ok()?;
    let correction = correction.parse::<f64>().ok()?.abs();
    let delay = delay.parse::<f64>().ok()?;
    let dispersion = dispersion.parse::<f64>().ok()?;
    let age = now_ms as f64 / 1000.0 - sampled;
    // Chrony's root distance plus outstanding system correction. Include the whole
    // command round trip and margin for wall/monotonic sampling and millisecond rounding.
    let error =
        ((correction + delay / 2.0 + dispersion) * 1000.0).ceil() + elapsed_ms as f64 + 12.0;
    if matches!(*reference, "00000000" | "7F7F0101")
        || !(1..16).contains(&stratum)
        || !(-0.5..=300.0).contains(&age)
        || delay < 0.0
        || dispersion < 0.0
        || !(0.0..=MAX_ERROR_MS as f64).contains(&error)
    {
        return None;
    }
    Some(Proof {
        earliest_unix_ms: now_ms.checked_sub(error as u64)?,
        latest_unix_ms: now_ms.checked_add(error as u64)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsynchronized_stale_and_fast_clocks() {
        let csv = "ABCDEF12,192.0.2.1,2,1700000000.0,0.012,0,0,0,0,0,0.010,0.020,32,Normal";
        let now = 1_700_000_001_000;
        let proof = tracking(csv, now, 1).unwrap();
        assert!(proof.valid());
        assert!(proof.earliest_unix_ms < now - 40);
        assert!(tracking(&csv.replace("0.012", "4.012"), now, 1).is_none());
        assert!(tracking(&csv.replace("Normal", "Not synchronised"), now, 1).is_none());
        assert!(tracking(csv, now + 301_000, 1).is_none());
    }
}
