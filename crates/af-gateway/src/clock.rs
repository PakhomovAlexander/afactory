//! Bounded clock width, contiguous timestamp window `W`, and callback retention horizon math.

use crate::error::{GatewayError, Result};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Conservative UTC clock interval `[lo_ms, hi_ms]` in Unix epoch milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcInterval {
    pub lo_ms: u64,
    pub hi_ms: u64,
}

impl UtcInterval {
    /// Construct an interval with symmetric half-width uncertainty `half_uncertainty_ms`.
    pub fn centered(now_ms: u64, half_uncertainty_ms: u64) -> Self {
        Self {
            lo_ms: now_ms.saturating_sub(half_uncertainty_ms),
            hi_ms: now_ms.saturating_add(half_uncertainty_ms),
        }
    }

    /// Construct an interval from explicit lower and upper bounds.
    pub const fn new(lo_ms: u64, hi_ms: u64) -> Self {
        Self { lo_ms, hi_ms }
    }

    /// Clock uncertainty width (`hi_ms - lo_ms`), returning `None` if the interval is inverted.
    pub fn width_ms(&self) -> Option<u64> {
        self.hi_ms.checked_sub(self.lo_ms)
    }
}

/// Contiguous accepted timestamp validity window `W = [lo_ms, hi_ms]`.
///
/// For any true wall-clock instant `t` inside `[utc_lo_ms, utc_hi_ms]`, every `ts` in `W`
/// satisfies `|ts - t| <= max_skew_ms`:
/// - `lo_ms = utc_hi_ms.saturating_sub(max_skew_ms)` (guarantees worst-case age `<= max_skew_ms`)
/// - `hi_ms = utc_lo_ms.saturating_add(max_skew_ms)` (guarantees worst-case lead `<= max_skew_ms`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContiguousWindow {
    pub lo_ms: u64,
    pub hi_ms: u64,
    pub clock_width_ms: u64,
}

impl ContiguousWindow {
    /// Derive the contiguous window `W` after enforcing `width_ms <= max_clock_width_ms`.
    pub fn from_interval(
        interval: UtcInterval,
        max_clock_width_ms: u64,
        max_skew_ms: u64,
    ) -> Result<Self> {
        let Some(width_ms) = interval.width_ms() else {
            return Err(GatewayError::ClockWidthExceeded {
                width_ms: u64::MAX,
                max_clock_width_ms,
            });
        };
        if width_ms > max_clock_width_ms {
            return Err(GatewayError::ClockWidthExceeded {
                width_ms,
                max_clock_width_ms,
            });
        }
        let lo_ms = interval.hi_ms.saturating_sub(max_skew_ms);
        let hi_ms = interval.lo_ms.saturating_add(max_skew_ms);
        if lo_ms > hi_ms {
            return Err(GatewayError::ClockWidthExceeded {
                width_ms,
                max_clock_width_ms,
            });
        }
        Ok(Self {
            lo_ms,
            hi_ms,
            clock_width_ms: width_ms,
        })
    }

    /// Validate that a signed ingress timestamp falls inside the contiguous window `W`.
    pub fn validate_timestamp(&self, timestamp_ms: u64) -> Result<()> {
        if timestamp_ms < self.lo_ms || timestamp_ms > self.hi_ms {
            return Err(GatewayError::TimestampOutOfWindow {
                timestamp_ms,
                window_lo_ms: self.lo_ms,
                window_hi_ms: self.hi_ms,
            });
        }
        Ok(())
    }
}

/// Conservative local clock slew error `err_local(duration_ms)` rounded up to milliseconds.
pub fn err_local_ms(duration_ms: u64, max_slew_ppm: u64) -> u64 {
    let numerator = u128::from(duration_ms)
        .saturating_mul(u128::from(max_slew_ppm))
        .saturating_add(999_999);
    u64::try_from(numerator / 1_000_000).unwrap_or(u64::MAX)
}

/// Parameters for buffering early callbacks through the full `suspend_wait` reconciliation horizon
/// from `LANGUAGE-SPEC.md`:
/// `deadline_anchor_utc_hi_ms + (reconcile_timeout_ms + cancel_grace_ms + grace_g_ms) + err_local(...) + max_clock_width_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionHorizon {
    pub deadline_anchor_utc_hi_ms: u64,
    pub reconcile_timeout_ms: u64,
    pub cancel_grace_ms: u64,
    pub grace_g_ms: u64,
    pub max_slew_ppm: u64,
    pub max_clock_width_ms: u64,
}

impl RetentionHorizon {
    /// Compute the conservative UTC millisecond timestamp until which callbacks MUST be retained.
    pub fn retain_until_utc_ms(&self) -> u64 {
        let tail_ms = self
            .reconcile_timeout_ms
            .saturating_add(self.cancel_grace_ms)
            .saturating_add(self.grace_g_ms);
        let slew_margin_ms = err_local_ms(tail_ms, self.max_slew_ppm);
        self.deadline_anchor_utc_hi_ms
            .saturating_add(tail_ms)
            .saturating_add(slew_margin_ms)
            .saturating_add(self.max_clock_width_ms)
    }
}

/// Clock source supplying bounded UTC intervals to the gateway.
pub trait ClockSource: Send + Sync {
    fn utc_interval(&self) -> UtcInterval;
}

/// System wall clock wrapped with a fixed symmetric uncertainty half-width.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    half_uncertainty_ms: u64,
}

impl SystemClock {
    pub const fn new(half_uncertainty_ms: u64) -> Self {
        Self {
            half_uncertainty_ms,
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new(0)
    }
}

impl ClockSource for SystemClock {
    fn utc_interval(&self) -> UtcInterval {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        UtcInterval::centered(now_ms, self.half_uncertainty_ms)
    }
}

/// Deterministic clock for tests and fault injection (clock skew / wide uncertainty intervals).
#[derive(Debug)]
pub struct TestClock {
    interval: Mutex<UtcInterval>,
}

impl TestClock {
    pub fn new(interval: UtcInterval) -> Self {
        Self {
            interval: Mutex::new(interval),
        }
    }

    pub fn set(&self, interval: UtcInterval) {
        *self.interval.lock().expect("test clock mutex") = interval;
    }

    pub fn advance_ms(&self, delta_ms: u64) {
        let mut guard = self.interval.lock().expect("test clock mutex");
        guard.lo_ms = guard.lo_ms.saturating_add(delta_ms);
        guard.hi_ms = guard.hi_ms.saturating_add(delta_ms);
    }
}

impl ClockSource for TestClock {
    fn utc_interval(&self) -> UtcInterval {
        *self.interval.lock().expect("test clock mutex")
    }
}
