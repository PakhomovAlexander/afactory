//! NTP slew-aware clock drift and remote retention (`err_remote`) deadline accounting.
//!
//! Implements the normative §7.2 bounds:
//! - Linux `CLOCK_BOOTTIME` minimum slew floor `100_500` ppm (`ADJ_TICK + ADJ_FREQUENCY`).
//! - `err_local(d) = ceil(d * rho_local / (1 - rho_local))`
//! - `err_remote(span) = ceil(span * rho_remote / (1 - rho_remote))`
//! - Retention safety: `span + err_remote(span) < min_retention_ms`.

use serde::{Deserialize, Serialize};

use super::{Error, Result};

/// Minimum conservative local slew floor on Linux (`ADJ_TICK + ADJ_FREQUENCY`), in ppm.
pub const MIN_LINUX_SLEW_PPM: u32 = 100_500;
const PPM_DENOMINATOR: u32 = 1_000_000;

/// Per-operation remote clock contract from `afl-ext/1` (`clock_contract`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockContract {
    pub max_clock_rate_error_ppm: u32,
    pub max_skew_ms: u64,
    pub worst_accept_delay_ms: u64,
    pub timestamp_granularity_ms: u64,
    pub min_retention_ms: u64,
}

/// Inputs to the §7.2 retention safety check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionCheckInput {
    /// Last durable cursor timestamp in UTC ms (`lo`).
    pub cursor_utc_ms: i64,
    /// Conservative upper UTC bound at current instant (`utc_hi(now)`).
    pub now_utc_hi_ms: i64,
    /// Active execution bound `A = timeout * (1 + retries) + max_retry_backoff_sum + reconcile_active_bound`.
    pub active_bound_ms: u64,
    /// Suspend wait bound `W_susp` (`0` unless `execution_mode == "suspend_wait"`).
    pub suspend_timeout_ms: u64,
    /// Suspend/poll worst-case jitter `S`.
    pub poll_jitter_ms: u64,
    /// Reconciliation grace window `G`.
    pub reconcile_grace_ms: u64,
    /// Effective local clock rate error `rho_local` in ppm.
    pub rho_local_ppm: u32,
    /// Remote operation clock contract.
    pub contract: ClockContract,
}

/// Computed conservative retention span and remote drift margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionReport {
    pub span_ms: u64,
    pub err_remote_ms: u64,
    pub total_ms: u64,
    pub min_retention_ms: u64,
}

/// Computes `rho_local >= rho_oscillator + rho_max_slew`, clamping `max_slew_ppm` to at
/// least `MIN_LINUX_SLEW_PPM` on Linux when OS slew is unconstrained.
pub fn effective_local_ppm(max_slew_ppm: u32, oscillator_ppm: u32) -> Result<u32> {
    let slew = if cfg!(target_os = "linux") {
        max_slew_ppm.max(MIN_LINUX_SLEW_PPM)
    } else {
        max_slew_ppm
    };
    slew.checked_add(oscillator_ppm)
        .filter(|ppm| *ppm < PPM_DENOMINATOR)
        .ok_or(Error::Deadline)
}

/// Computes `ceil(duration_ms * rho / (1 - rho))` where `rho = rate_ppm / 1_000_000`.
pub fn err_rate(duration_ms: u64, rate_ppm: u32) -> Result<u64> {
    if rate_ppm >= PPM_DENOMINATOR {
        return Err(Error::Deadline);
    }
    if duration_ms == 0 || rate_ppm == 0 {
        return Ok(0);
    }
    let numerator = u128::from(duration_ms) * u128::from(rate_ppm);
    let denominator = u128::from(PPM_DENOMINATOR - rate_ppm);
    u64::try_from(numerator.div_ceil(denominator)).map_err(|_| Error::Deadline)
}

/// Local slew error margin `err_local(d) = ceil(d * rho_local / (1 - rho_local))`.
pub fn err_local(duration_ms: u64, rho_local_ppm: u32) -> Result<u64> {
    err_rate(duration_ms, rho_local_ppm)
}

/// Remote clock rate error margin `err_remote(span) = ceil(span * rho_remote / (1 - rho_remote))`.
pub fn err_remote(span_ms: u64, rho_remote_ppm: u32) -> Result<u64> {
    err_rate(span_ms, rho_remote_ppm)
}

pub(super) fn inflate_local(duration_ms: u64, rho_local_ppm: u32) -> Result<u64> {
    duration_ms
        .checked_add(err_local(duration_ms, rho_local_ppm)?)
        .ok_or(Error::Deadline)
}

/// Largest boot-clock offset whose inflated UTC deadline has elapsed.
pub(super) fn elapsed_local(utc_ms: u64, rho_local_ppm: u32) -> u64 {
    let elapsed = u128::from(utc_ms) * u128::from(PPM_DENOMINATOR - rho_local_ppm)
        / u128::from(PPM_DENOMINATOR);
    elapsed as u64
}

/// Evaluates the exact §7.2 retention safety inequality:
/// `span + err_remote(span) < min_retention_ms`.
pub fn check_retention_safety(input: &RetentionCheckInput) -> Result<RetentionReport> {
    if input.cursor_utc_ms < 0 || input.now_utc_hi_ms < input.cursor_utc_ms {
        return Err(Error::Deadline);
    }
    let elapsed_utc = u64::try_from(
        input
            .now_utc_hi_ms
            .checked_sub(input.cursor_utc_ms)
            .ok_or(Error::Deadline)?,
    )
    .map_err(|_| Error::Deadline)?;

    let c_op = input
        .contract
        .max_skew_ms
        .checked_add(input.contract.worst_accept_delay_ms)
        .and_then(|v| v.checked_add(input.contract.timestamp_granularity_ms))
        .ok_or(Error::Deadline)?;

    let two_s = input.poll_jitter_ms.checked_mul(2).ok_or(Error::Deadline)?;
    let span_ms = elapsed_utc
        .checked_add(c_op)
        .and_then(|v| {
            v.checked_add(inflate_local(input.active_bound_ms, input.rho_local_ppm).ok()?)
        })
        .and_then(|v| {
            v.checked_add(inflate_local(input.suspend_timeout_ms, input.rho_local_ppm).ok()?)
        })
        .and_then(|v| v.checked_add(inflate_local(two_s, input.rho_local_ppm).ok()?))
        .and_then(|v| {
            v.checked_add(inflate_local(input.reconcile_grace_ms, input.rho_local_ppm).ok()?)
        })
        .ok_or(Error::Deadline)?;

    let err_remote_ms = err_remote(span_ms, input.contract.max_clock_rate_error_ppm)?;
    let total_ms = span_ms.checked_add(err_remote_ms).ok_or(Error::Deadline)?;
    if total_ms >= input.contract.min_retention_ms {
        return Err(Error::Deadline);
    }

    Ok(RetentionReport {
        span_ms,
        err_remote_ms,
        total_ms,
        min_retention_ms: input.contract.min_retention_ms,
    })
}
