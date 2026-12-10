//! Bounded clock width, contiguous timestamp window `W`, and callback retention horizon math.

use crate::config::DEFAULT_MAX_SLEW_PPM;
use crate::error::{GatewayError, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum permitted non-step sampling skew between wall clock and suspend-aware boot clock
/// beyond conservative slew (`err_local_ms(boot_age_ms, max_slew_ppm)`).
const SYNC_FILE_STEP_TOLERANCE_MS: u64 = 100;
/// Maximum tolerated forward lead of a systemd `NTPMessage` `DestinationTimestamp` ahead of
/// local `now_ms` (accounts for 1-second timestamp formatting resolution without masking
/// backward wall-clock steps).
const TIMEDATECTL_FUTURE_TOLERANCE_MS: u64 = 1_000;
/// Worst-case RFC 5905 `|offset| + delay/2` quantization error from `timedatectl show-timesync`
/// formatting `OriginateTimestamp`, `ReceiveTimestamp`, `TransmitTimestamp`, and
/// `DestinationTimestamp` at 1-second resolution (`T_i in [t_i, t_i + 1000)` implies
/// `|theta_true| + delta_true/2 = max(T2 - T1, T4 - T3) < max(t2 - t1, t4 - t3) + 1000`).
const TIMEDATECTL_TIMESTAMP_QUANTIZATION_MS: u64 = 1_000;
/// Minimum tolerated raw RFC 5905 peer delay `(t4 - t1) - (t3 - t2)` under 1-second truncation
/// (`(f4 + f2) - (f1 + f3) in (-2000, +2000)`). Values below `-2000 ms` indicate an invalid
/// exchange and fail closed.
const TIMEDATECTL_MIN_RAW_DELAY_MS: i128 = -2_000;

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

/// Conservative local clock slew error `err_local(duration_ms)` from `LANGUAGE-SPEC.md`:
/// `ceil(duration_ms * rho_local / (1 - rho_local))`, where `rho_local = max_slew_ppm / 1_000_000`.
///
/// Fails closed if `max_slew_ppm >= 1_000_000` or if the result overflows `u64`.
pub fn err_local_ms(duration_ms: u64, max_slew_ppm: u64) -> Result<u64> {
    if max_slew_ppm >= 1_000_000 {
        return Err(GatewayError::InvalidConfig(format!(
            "max_slew_ppm {max_slew_ppm} must be strictly less than 1_000_000"
        )));
    }
    if duration_ms == 0 || max_slew_ppm == 0 {
        return Ok(0);
    }
    let denom = 1_000_000u128 - u128::from(max_slew_ppm);
    let product = u128::from(duration_ms)
        .checked_mul(u128::from(max_slew_ppm))
        .ok_or_else(|| {
            GatewayError::InvalidConfig("err_local_ms numerator overflow".to_string())
        })?;
    let rounded = product
        .checked_add(denom - 1)
        .ok_or_else(|| GatewayError::InvalidConfig("err_local_ms rounding overflow".to_string()))?;
    u64::try_from(rounded / denom)
        .map_err(|_| GatewayError::InvalidConfig("err_local_ms overflows u64".to_string()))
}

/// Parameters for buffering early callbacks through the full `suspend_wait` reconciliation horizon
/// from `LANGUAGE-SPEC.md`:
/// `deadline_anchor_utc_hi_ms + (reconcile_timeout_ms + cancel_grace_ms + grace_g_ms) + err_local(...) + max_clock_width_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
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
    pub fn retain_until_utc_ms(&self) -> Result<u64> {
        let tail_ms = self
            .reconcile_timeout_ms
            .checked_add(self.cancel_grace_ms)
            .and_then(|v| v.checked_add(self.grace_g_ms))
            .ok_or_else(|| GatewayError::InvalidConfig("retention tail overflow".to_string()))?;
        let slew_margin_ms = err_local_ms(tail_ms, self.max_slew_ppm)?;
        self.deadline_anchor_utc_hi_ms
            .checked_add(tail_ms)
            .and_then(|v| v.checked_add(slew_margin_ms))
            .and_then(|v| v.checked_add(self.max_clock_width_ms))
            .ok_or_else(|| GatewayError::InvalidConfig("retention horizon overflow".to_string()))
    }
}

/// Clock source supplying bounded UTC intervals to the gateway.
///
/// Implementations MUST fail closed (`Err(GatewayError::ClockUnsynchronized(_))`) whenever a
/// current, conservative UTC uncertainty bound cannot be established.
pub trait ClockSource: Send + Sync {
    fn utc_interval(&self) -> Result<UtcInterval>;
}

/// JSON document format for a host-maintained clock synchronization status file.
///
/// Requires `boot_id` (current host boot identity) and `observed_boottime_ms` (suspend-aware host
/// boot clock in milliseconds) so observations from a prior boot or across a wall-clock step
/// cannot be accepted.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncStatusFile {
    synchronized: bool,
    utc_half_uncertainty_ms: u64,
    observed_unix_ms: u64,
    observed_boottime_ms: u64,
    pub boot_id: String,
}

/// Monotonic boot-clock anchor for a verified `timedatectl show-timesync` NTP exchange.
///
/// Prevents a forward or backward wall-clock step smaller than `PollIntervalUSec` from being
/// misclassified as elapsed sample age against a previously observed `DestinationTimestamp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimedatectlAnchor {
    dest_ts_ms: u64,
    observed_boottime_ms: u64,
    observed_wall_ms: u64,
    anchored_half_ms: u64,
    initial_age_ms: u64,
}

/// Production host UTC clock source that establishes a live conservative uncertainty bound
/// from either a host-maintained sync status file or host NTP tooling (`chronyc` / `timedatectl`),
/// failing closed whenever synchronization is lost or cannot be verified.
#[derive(Debug, Clone)]
pub struct SystemClock {
    mode: SystemClockMode,
    max_slew_ppm: u64,
    timedatectl_anchor: Arc<Mutex<Option<TimedatectlAnchor>>>,
}

#[derive(Debug, Clone)]
enum SystemClockMode {
    HostNtp,
    SyncFile { path: PathBuf, max_age_ms: u64 },
}

fn validate_max_slew_ppm(max_slew_ppm: u64) -> Result<()> {
    if !(DEFAULT_MAX_SLEW_PPM..1_000_000).contains(&max_slew_ppm) {
        return Err(GatewayError::InvalidConfig(format!(
            "max_slew_ppm must be within [{DEFAULT_MAX_SLEW_PPM}, 999_999]"
        )));
    }
    Ok(())
}

impl SystemClock {
    /// Query live host NTP synchronization (`chronyc` / `timedatectl`), failing closed if
    /// unsynchronized or unavailable, using `max_slew_ppm` for elapsed-time uncertainty.
    pub fn host_ntp(max_slew_ppm: u64) -> Result<Self> {
        validate_max_slew_ppm(max_slew_ppm)?;
        Ok(Self {
            mode: SystemClockMode::HostNtp,
            max_slew_ppm,
            timedatectl_anchor: Arc::new(Mutex::new(None)),
        })
    }

    /// Read live UTC uncertainty bounds from a host-maintained JSON sync status file, failing
    /// closed when the file is missing, unsynchronized, malformed, unanchored, older than
    /// `max_age_ms`, or inconsistent with the suspend-aware boot clock due to a wall-clock step.
    pub fn from_sync_file(
        path: impl Into<PathBuf>,
        max_age_ms: u64,
        max_slew_ppm: u64,
    ) -> Result<Self> {
        validate_max_slew_ppm(max_slew_ppm)?;
        Ok(Self {
            mode: SystemClockMode::SyncFile {
                path: path.into(),
                max_age_ms,
            },
            max_slew_ppm,
            timedatectl_anchor: Arc::new(Mutex::new(None)),
        })
    }

    pub fn max_slew_ppm(&self) -> u64 {
        self.max_slew_ppm
    }

    fn current_unix_ms() -> Result<u64> {
        let dur = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| {
            GatewayError::ClockUnsynchronized("system clock is before UNIX_EPOCH".to_string())
        })?;
        u64::try_from(dur.as_millis())
            .map_err(|_| GatewayError::ClockUnsynchronized("system clock overflow".to_string()))
    }

    /// Read the host's suspend-aware monotonic boot clock in milliseconds.
    pub fn current_boottime_ms() -> Result<u64> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);

        let secs = u64::try_from(ts.tv_sec).map_err(|_| {
            GatewayError::ClockUnsynchronized("negative boot clock seconds".to_string())
        })?;
        let nanos = u64::try_from(ts.tv_nsec).map_err(|_| {
            GatewayError::ClockUnsynchronized("negative boot clock nanoseconds".to_string())
        })?;
        secs.checked_mul(1_000)
            .and_then(|ms| ms.checked_add(nanos / 1_000_000))
            .ok_or_else(|| GatewayError::ClockUnsynchronized("boot clock overflow".to_string()))
    }

    /// Read the host's current boot identifier, cached once per process.
    pub fn current_boot_id() -> Result<String> {
        static BOOT_ID: OnceLock<String> = OnceLock::new();
        if let Some(id) = BOOT_ID.get() {
            return Ok(id.clone());
        }
        let id = Self::read_host_boot_id()?;
        let _ = BOOT_ID.set(id.clone());
        Ok(id)
    }

    #[cfg(target_os = "linux")]
    fn read_host_boot_id() -> Result<String> {
        let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(|err| {
            GatewayError::ClockUnsynchronized(format!("cannot read host boot_id: {err}"))
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(GatewayError::ClockUnsynchronized(
                "host boot_id from /proc/sys/kernel/random/boot_id is empty".to_string(),
            ));
        }
        Ok(trimmed.to_string())
    }

    #[cfg(target_os = "macos")]
    fn read_host_boot_id() -> Result<String> {
        let output = Command::new("sysctl")
            .args(["-n", "kern.bootsessionuuid"])
            .output()
            .map_err(|err| {
                GatewayError::ClockUnsynchronized(format!(
                    "failed to execute sysctl for host boot_id: {err}"
                ))
            })?;
        if !output.status.success() {
            return Err(GatewayError::ClockUnsynchronized(
                "sysctl kern.bootsessionuuid exited non-zero".to_string(),
            ));
        }
        let raw = std::str::from_utf8(&output.stdout).map_err(|_| {
            GatewayError::ClockUnsynchronized(
                "sysctl kern.bootsessionuuid returned non-UTF-8 output".to_string(),
            )
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(GatewayError::ClockUnsynchronized(
                "sysctl kern.bootsessionuuid returned empty boot_id".to_string(),
            ));
        }
        Ok(trimmed.to_string())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn read_host_boot_id() -> Result<String> {
        Err(GatewayError::ClockUnsynchronized(
            "host boot_id unavailable on this platform".to_string(),
        ))
    }

    /// Evaluate a sync-file observation against explicit wall-clock, suspend-aware boot-clock,
    /// and host `boot_id` readings, failing closed on staleness, unanchored files, reboots,
    /// backward jumps, or wall-clock steps.
    pub fn probe_sync_file_at(
        path: &Path,
        max_age_ms: u64,
        max_slew_ppm: u64,
        now_unix_ms: u64,
        now_boottime_ms: u64,
        current_boot_id: &str,
    ) -> Result<UtcInterval> {
        validate_max_slew_ppm(max_slew_ppm)?;
        let current_boot_id = current_boot_id.trim();
        if current_boot_id.is_empty() {
            return Err(GatewayError::ClockUnsynchronized(
                "host boot_id must not be empty".to_string(),
            ));
        }
        let raw = std::fs::read_to_string(path).map_err(|err| {
            GatewayError::ClockUnsynchronized(format!("cannot read clock sync status file: {err}"))
        })?;
        let status: SyncStatusFile = serde_json::from_str(&raw).map_err(|err| {
            GatewayError::ClockUnsynchronized(format!("malformed clock sync status file: {err}"))
        })?;
        if !status.synchronized {
            return Err(GatewayError::ClockUnsynchronized(
                "host clock sync status reports synchronized=false".to_string(),
            ));
        }
        let status_boot_id = status.boot_id.trim();
        if status_boot_id.is_empty() {
            return Err(GatewayError::ClockUnsynchronized(
                "clock sync status file has empty boot_id".to_string(),
            ));
        }
        if status_boot_id != current_boot_id {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "host rebooted since sync observation (boot_id mismatch: observed={status_boot_id}, current={current_boot_id})"
            )));
        }
        let Some(boot_age_ms) = now_boottime_ms.checked_sub(status.observed_boottime_ms) else {
            return Err(GatewayError::ClockUnsynchronized(
                "boot clock moved backward or host rebooted since sync observation".to_string(),
            ));
        };
        let Some(wall_age_ms) = now_unix_ms.checked_sub(status.observed_unix_ms) else {
            return Err(GatewayError::ClockUnsynchronized(
                "wall clock stepped backward since sync observation".to_string(),
            ));
        };
        let lo_age_ms = boot_age_ms.min(wall_age_ms);
        let hi_age_ms = boot_age_ms.max(wall_age_ms);
        if hi_age_ms > max_age_ms {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "clock sync status is stale ({hi_age_ms} ms > {max_age_ms} ms)"
            )));
        }
        let drift_since_obs_ms = err_local_ms(boot_age_ms, max_slew_ppm).unwrap_or(u64::MAX);
        let max_allowed_step_ms = drift_since_obs_ms.saturating_add(SYNC_FILE_STEP_TOLERANCE_MS);
        if wall_age_ms.abs_diff(boot_age_ms) > max_allowed_step_ms {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "wall-clock step discontinuity detected since sync observation (wall_age_ms={wall_age_ms}, boot_age_ms={boot_age_ms}, max_allowed_diff_ms={max_allowed_step_ms})"
            )));
        }
        let lo_ms = status
            .observed_unix_ms
            .saturating_add(lo_age_ms)
            .saturating_sub(status.utc_half_uncertainty_ms)
            .saturating_sub(drift_since_obs_ms);
        let hi_ms = status
            .observed_unix_ms
            .saturating_add(hi_age_ms)
            .saturating_add(status.utc_half_uncertainty_ms)
            .saturating_add(drift_since_obs_ms);
        Ok(UtcInterval::new(lo_ms, hi_ms))
    }

    fn probe_host_ntp(&self) -> Result<UtcInterval> {
        let started = std::time::Instant::now();
        let mut interval = select_host_ntp_interval(
            || {
                let Some(half_ms) = probe_chronyc_half_uncertainty_ms()? else {
                    return Ok(None);
                };
                let now_ms = Self::current_unix_ms()?;
                Ok(Some(UtcInterval::centered(now_ms, half_ms)))
            },
            || probe_timedatectl_interval(&self.timedatectl_anchor, self.max_slew_ppm),
        )?;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        // Conservatively widen the returned interval by the full probe duration plus configured
        // slew over that interval.
        let elapsed_slew = err_local_ms(elapsed_ms, self.max_slew_ppm).unwrap_or(u64::MAX);
        interval.lo_ms = interval
            .lo_ms
            .saturating_sub(elapsed_ms)
            .saturating_sub(elapsed_slew);
        interval.hi_ms = interval
            .hi_ms
            .saturating_add(elapsed_ms)
            .saturating_add(elapsed_slew);
        Ok(interval)
    }
}

/// Select the first verified host NTP UTC interval source: prefer `chronyc`, and fall back to
/// `timedatectl` whenever `chronyc` is either not installed (`Ok(None)`) or cannot reach a
/// synchronized `chronyd` (`Err(_)`). Fail closed with a combined error if neither source yields a
/// verified synchronized bound.
fn select_host_ntp_interval<FChronyc, FTimedatectl>(
    probe_chronyc: FChronyc,
    probe_timedatectl: FTimedatectl,
) -> Result<UtcInterval>
where
    FChronyc: FnOnce() -> Result<Option<UtcInterval>>,
    FTimedatectl: FnOnce() -> Result<Option<UtcInterval>>,
{
    let chronyc_err = match probe_chronyc() {
        Ok(Some(interval)) => return Ok(interval),
        Ok(None) => None,
        Err(err) => Some(err),
    };
    match probe_timedatectl() {
        Ok(Some(interval)) => Ok(interval),
        Ok(None) => match chronyc_err {
            Some(ch_err) => Err(GatewayError::ClockUnsynchronized(format!(
                "chronyc failed ({ch_err}); timedatectl unavailable"
            ))),
            None => Err(GatewayError::ClockUnsynchronized(
                "no verified host NTP uncertainty source (chronyc/timedatectl or --clock-sync-file) is available"
                    .to_string(),
            )),
        },
        Err(td_err) => match chronyc_err {
            Some(ch_err) => Err(GatewayError::ClockUnsynchronized(format!(
                "chronyc failed ({ch_err}); timedatectl failed ({td_err})"
            ))),
            None => Err(td_err),
        },
    }
}

/// Probe `chronyc -c tracking` (CSV) and return conservative half-uncertainty in milliseconds.
/// Returns `Ok(None)` if `chronyc` is not installed; returns `Err(ClockUnsynchronized)` if
/// `chronyc` reports an unsynchronized clock.
fn probe_chronyc_half_uncertainty_ms() -> Result<Option<u64>> {
    let output = match Command::new("chronyc").args(["-c", "tracking"]).output() {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "failed to execute chronyc: {err}"
            )));
        }
    };
    if !output.status.success() {
        return Err(GatewayError::ClockUnsynchronized(
            "chronyc tracking exited non-zero".to_string(),
        ));
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<&str> = line.trim().split(',').collect();
    // chronyc -c tracking fields:
    // 0:ref_id, 1:ref_ip, 2:stratum, 3:ref_time, 4:system_time_offset_s,
    // 5:last_offset_s, 6:rms_offset_s, 7:freq_ppm, 8:residual_freq_ppm,
    // 9:skew_ppm, 10:root_delay_s, 11:root_dispersion_s, 12:update_interval_s, 13:leap_status
    if fields.len() < 14 {
        return Err(GatewayError::ClockUnsynchronized(
            "unexpected chronyc tracking CSV format".to_string(),
        ));
    }
    let leap_status = fields[13].trim();
    if leap_status.eq_ignore_ascii_case("Not synchronised") || leap_status.is_empty() {
        return Err(GatewayError::ClockUnsynchronized(
            "chronyc reports clock is not synchronised".to_string(),
        ));
    }
    let parse_abs_s = |s: &str| -> Result<f64> {
        let val: f64 = s.trim().parse().map_err(|_| {
            GatewayError::ClockUnsynchronized("invalid numeric field in chronyc output".to_string())
        })?;
        if !val.is_finite() {
            return Err(GatewayError::ClockUnsynchronized(
                "non-finite numeric field in chronyc output".to_string(),
            ));
        }
        Ok(val.abs())
    };
    let sys_offset_s = parse_abs_s(fields[4])?;
    let root_delay_s = parse_abs_s(fields[10])?;
    let root_disp_s = parse_abs_s(fields[11])?;
    // Conservative half-width: |system_time_offset| + root_delay/2 + root_dispersion, rounded up.
    let half_ms = ((sys_offset_s + root_delay_s * 0.5 + root_disp_s) * 1000.0).ceil();
    if !half_ms.is_finite() || half_ms < 0.0 || half_ms > u64::MAX as f64 {
        return Err(GatewayError::ClockUnsynchronized(
            "chronyc uncertainty bound out of range".to_string(),
        ));
    }
    Ok(Some(half_ms as u64))
}

/// Parse a systemd duration string (e.g. `"5s"`, `"500ms"`, `"2500us"`, `"2min 4s"`, or raw
/// integer microseconds) into floating-point milliseconds.
fn parse_systemd_duration_ms_f64(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(us) = trimmed.parse::<u64>() {
        return Some((us as f64) / 1000.0);
    }
    let mut total_ms: f64 = 0.0;
    let mut matched = false;
    for token in trimmed.split_whitespace() {
        matched = true;
        let (num_str, mult_ms) = if let Some(s) = token.strip_suffix("ms") {
            (s, 1.0)
        } else if let Some(s) = token.strip_suffix("us") {
            (s, 0.001)
        } else if let Some(s) = token.strip_suffix("min") {
            (s, 60_000.0)
        } else if let Some(s) = token.strip_suffix('h') {
            (s, 3_600_000.0)
        } else if let Some(s) = token.strip_suffix('d') {
            (s, 86_400_000.0)
        } else if let Some(s) = token.strip_suffix('s') {
            (s, 1000.0)
        } else {
            return None;
        };
        let val = num_str.parse::<f64>().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }
        total_ms += val * mult_ms;
    }
    if !matched || !total_ms.is_finite() || total_ms < 0.0 {
        return None;
    }
    Some(total_ms)
}

/// Parse a systemd duration string into milliseconds, rounding up conservatively.
fn parse_systemd_duration_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(us) = trimmed.parse::<u64>() {
        return Some(us.div_ceil(1000));
    }
    let total_ms = parse_systemd_duration_ms_f64(trimmed)?;
    let ceiled = total_ms.ceil();
    if !ceiled.is_finite() || ceiled < 0.0 || ceiled > u64::MAX as f64 {
        return None;
    }
    Some(ceiled as u64)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

/// Parse a standard systemd UTC timestamp (e.g. `"Thu 2026-12-10 02:30:00 UTC"` or
/// `"2026-12-10 02:30:00.123 UTC"`) into Unix epoch milliseconds.
///
/// Rejects non-UTC timezones, pre-1970 dates, and invalid calendar dates (including non-leap-year
/// Feb 29).
fn parse_systemd_utc_timestamp_ms(raw: &str) -> Option<u64> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    let (date_str, time_str, tz_str) = match tokens.as_slice() {
        [weekday, date, time, tz] => {
            if !matches!(
                *weekday,
                "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
            ) {
                return None;
            }
            (*date, *time, *tz)
        }
        [date, time, tz] => (*date, *time, *tz),
        _ => return None,
    };
    if tz_str != "UTC" {
        return None;
    }

    let mut date_parts = date_str.split('-');
    let year_s = date_parts.next()?;
    let month_s = date_parts.next()?;
    let day_s = date_parts.next()?;
    if date_parts.next().is_some() || year_s.len() != 4 || month_s.len() != 2 || day_s.len() != 2 {
        return None;
    }
    let year: i64 = year_s.parse().ok()?;
    let month: u32 = month_s.parse().ok()?;
    let day: u32 = day_s.parse().ok()?;
    if year < 1970 {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if day == 0 || day > max_day {
        return None;
    }

    let (hms_str, frac_ms) = match time_str.split_once('.') {
        Some((hms, frac)) => {
            if frac.is_empty() || frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut ms_val: u64 = 0;
            for idx in 0..3 {
                let digit = frac
                    .as_bytes()
                    .get(idx)
                    .map(|b| u64::from(b - b'0'))
                    .unwrap_or(0);
                ms_val = ms_val * 10 + digit;
            }
            (hms, ms_val)
        }
        None => (time_str, 0),
    };
    let mut time_parts = hms_str.split(':');
    let hour_s = time_parts.next()?;
    let minute_s = time_parts.next()?;
    let second_s = time_parts.next()?;
    if time_parts.next().is_some()
        || hour_s.len() != 2
        || minute_s.len() != 2
        || second_s.len() != 2
    {
        return None;
    }
    let hour: u64 = hour_s.parse().ok()?;
    let minute: u64 = minute_s.parse().ok()?;
    let second: u64 = second_s.parse().ok()?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    // Howard Hinnant's Gregorian civil-to-days conversion (days since 1970-01-01).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    let days_u64 = u64::try_from(days).ok()?;

    days_u64
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?
        .checked_mul(1_000)?
        .checked_add(frac_ms)
}

/// Parsed, validated `timedatectl show` / `timedatectl show-timesync` NTP exchange summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimedatectlSample {
    dest_ts_ms: u64,
    poll_interval_ms: u64,
    base_half_ms: u64,
}

/// Parse `timedatectl show` (timedated) and `timedatectl show-timesync` (timesyncd) outputs into a
/// validated NTP exchange summary with conservative base half-uncertainty at `DestinationTimestamp`.
fn parse_timedatectl_timesync_sample(
    show_text: &str,
    timesync_text: &str,
) -> Result<TimedatectlSample> {
    let mut synced = false;
    for line in show_text.lines() {
        if let Some(v) = line.strip_prefix("NTPSynchronized=") {
            synced = v.trim() == "yes";
        }
    }
    if !synced {
        return Err(GatewayError::ClockUnsynchronized(
            "timedatectl reports NTPSynchronized=no".to_string(),
        ));
    }
    let mut root_dist_max_ms: Option<f64> = None;
    let mut poll_interval_ms: Option<u64> = None;
    let mut has_ntp_message = false;
    let mut leap: Option<u8> = None;
    let mut ignored: Option<bool> = None;
    let mut precision: Option<i8> = None;
    let mut root_delay_ms: Option<f64> = None;
    let mut root_dispersion_ms: Option<f64> = None;
    let mut ntp_jitter_ms: f64 = 0.0;
    let mut origin_ts_ms: Option<u64> = None;
    let mut recv_ts_ms: Option<u64> = None;
    let mut xmit_ts_ms: Option<u64> = None;
    let mut dest_ts_ms: Option<u64> = None;

    for line in timesync_text.lines() {
        if let Some(v) = line.strip_prefix("RootDistanceMaxUSec=") {
            let parsed = parse_systemd_duration_ms_f64(v).ok_or_else(|| {
                GatewayError::ClockUnsynchronized(
                    "timedatectl show-timesync reported invalid RootDistanceMaxUSec".to_string(),
                )
            })?;
            root_dist_max_ms = Some(parsed);
        } else if let Some(v) = line.strip_prefix("PollIntervalUSec=") {
            poll_interval_ms = parse_systemd_duration_ms(v);
        } else if let Some(v) = line.strip_prefix("NTPMessage=") {
            let trimmed = v.trim();
            if let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                let inner = inner.trim();
                if !inner.is_empty() {
                    has_ntp_message = true;
                    for part in inner.split(',') {
                        let Some((k, val)) = part.trim().split_once('=') else {
                            continue;
                        };
                        let k = k.trim();
                        let val = val.trim();
                        match k {
                            "Leap" => {
                                let parsed = val.parse::<u8>().map_err(|_| {
                                    GatewayError::ClockUnsynchronized(
                                        "timedatectl NTPMessage reported invalid Leap".to_string(),
                                    )
                                })?;
                                leap = Some(parsed);
                            }
                            "Ignored" => {
                                ignored = match val {
                                    "no" => Some(false),
                                    "yes" => Some(true),
                                    _ => {
                                        return Err(GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported invalid Ignored flag"
                                                .to_string(),
                                        ));
                                    }
                                };
                            }
                            "Precision" => {
                                let parsed = val.parse::<i8>().map_err(|_| {
                                    GatewayError::ClockUnsynchronized(
                                        "timedatectl NTPMessage reported invalid Precision"
                                            .to_string(),
                                    )
                                })?;
                                precision = Some(parsed);
                            }
                            "RootDelay" => {
                                let parsed =
                                    parse_systemd_duration_ms_f64(val).ok_or_else(|| {
                                        GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported invalid RootDelay"
                                                .to_string(),
                                        )
                                    })?;
                                root_delay_ms = Some(parsed);
                            }
                            "RootDispersion" => {
                                let parsed =
                                    parse_systemd_duration_ms_f64(val).ok_or_else(|| {
                                        GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported invalid RootDispersion"
                                                .to_string(),
                                        )
                                    })?;
                                root_dispersion_ms = Some(parsed);
                            }
                            "Jitter" => {
                                ntp_jitter_ms =
                                    parse_systemd_duration_ms_f64(val).ok_or_else(|| {
                                        GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported invalid Jitter"
                                                .to_string(),
                                        )
                                    })?;
                            }
                            "OriginateTimestamp" => {
                                let parsed =
                                    parse_systemd_utc_timestamp_ms(val).ok_or_else(|| {
                                        GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported unparseable OriginateTimestamp"
                                                .to_string(),
                                        )
                                    })?;
                                origin_ts_ms = Some(parsed);
                            }
                            "ReceiveTimestamp" => {
                                let parsed =
                                    parse_systemd_utc_timestamp_ms(val).ok_or_else(|| {
                                        GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported unparseable ReceiveTimestamp"
                                                .to_string(),
                                        )
                                    })?;
                                recv_ts_ms = Some(parsed);
                            }
                            "TransmitTimestamp" => {
                                let parsed =
                                    parse_systemd_utc_timestamp_ms(val).ok_or_else(|| {
                                        GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported unparseable TransmitTimestamp"
                                                .to_string(),
                                        )
                                    })?;
                                xmit_ts_ms = Some(parsed);
                            }
                            "DestinationTimestamp" => {
                                let parsed =
                                    parse_systemd_utc_timestamp_ms(val).ok_or_else(|| {
                                        GatewayError::ClockUnsynchronized(
                                            "timedatectl NTPMessage reported unparseable DestinationTimestamp"
                                                .to_string(),
                                        )
                                    })?;
                                dest_ts_ms = Some(parsed);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    if !has_ntp_message {
        return Err(GatewayError::ClockUnsynchronized(
            "timedatectl show-timesync reports no synchronized NTPMessage".to_string(),
        ));
    }
    match ignored {
        Some(false) => {}
        Some(true) => {
            return Err(GatewayError::ClockUnsynchronized(
                "timedatectl NTPMessage reports Ignored=yes".to_string(),
            ));
        }
        None => {
            return Err(GatewayError::ClockUnsynchronized(
                "timedatectl NTPMessage missing Ignored field".to_string(),
            ));
        }
    }
    match leap {
        Some(l) if l < 3 => {}
        Some(l) => {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "timedatectl NTPMessage reports unsynchronized Leap={l}"
            )));
        }
        None => {
            return Err(GatewayError::ClockUnsynchronized(
                "timedatectl NTPMessage missing Leap field".to_string(),
            ));
        }
    }
    let precision = precision.ok_or_else(|| {
        GatewayError::ClockUnsynchronized("timedatectl NTPMessage missing Precision".to_string())
    })?;
    if precision > 0 {
        return Err(GatewayError::ClockUnsynchronized(format!(
            "timedatectl NTPMessage reported invalid positive Precision={precision}"
        )));
    }
    let precision_ms_f64 = (2.0_f64.powi(i32::from(precision)) * 1_000.0).ceil();
    if !precision_ms_f64.is_finite() || precision_ms_f64 < 0.0 || precision_ms_f64 > u64::MAX as f64
    {
        return Err(GatewayError::ClockUnsynchronized(
            "timedatectl NTPMessage Precision bound out of range".to_string(),
        ));
    }
    let precision_ms = precision_ms_f64 as u64;

    let root_delay_ms = root_delay_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized("timedatectl NTPMessage missing RootDelay".to_string())
    })?;
    let root_dispersion_ms = root_dispersion_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl NTPMessage missing RootDispersion".to_string(),
        )
    })?;
    let origin_ts_ms = origin_ts_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl NTPMessage missing OriginateTimestamp".to_string(),
        )
    })?;
    let recv_ts_ms = recv_ts_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl NTPMessage missing ReceiveTimestamp".to_string(),
        )
    })?;
    let xmit_ts_ms = xmit_ts_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl NTPMessage missing TransmitTimestamp".to_string(),
        )
    })?;
    let dest_ts_ms = dest_ts_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl NTPMessage missing DestinationTimestamp".to_string(),
        )
    })?;
    let poll_ms = poll_interval_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl show-timesync did not report PollIntervalUSec".to_string(),
        )
    })?;

    // RFC 5905 Section 8: peer round-trip delay delta = (T4 - T1) - (T3 - T2) and
    // local clock offset theta = ((T2 - T1) + (T3 - T4)) / 2.
    let t1 = i128::from(origin_ts_ms);
    let t2 = i128::from(recv_ts_ms);
    let t3 = i128::from(xmit_ts_ms);
    let t4 = i128::from(dest_ts_ms);
    let raw_delay_ms = (t4 - t1) - (t3 - t2);
    if raw_delay_ms < TIMEDATECTL_MIN_RAW_DELAY_MS {
        return Err(GatewayError::ClockUnsynchronized(format!(
            "timedatectl NTPMessage reported invalid negative peer delay ({raw_delay_ms} ms)"
        )));
    }
    let clamped_delay_ms = u64::try_from(raw_delay_ms.max(0)).map_err(|_| {
        GatewayError::ClockUnsynchronized(
            "timedatectl NTPMessage peer delay out of range".to_string(),
        )
    })?;
    let peer_delay_half_ms = clamped_delay_ms.div_ceil(2);
    let raw_offset_ms =
        u64::try_from(((t2 - t1) + (t3 - t4)).unsigned_abs().div_ceil(2)).map_err(|_| {
            GatewayError::ClockUnsynchronized(
                "timedatectl NTPMessage clock offset out of range".to_string(),
            )
        })?;

    let root_distance_ms = root_delay_ms * 0.5 + root_dispersion_ms;
    let sync_distance_ms = peer_delay_half_ms as f64 + root_distance_ms;
    if let Some(max_ms) = root_dist_max_ms
        && sync_distance_ms > max_ms
    {
        return Err(GatewayError::ClockUnsynchronized(format!(
            "timedatectl NTPMessage sync distance ({sync_distance_ms:.3} ms) exceeds RootDistanceMaxUSec ({max_ms:.3} ms)"
        )));
    }

    let measured_base_f64 = (root_distance_ms + ntp_jitter_ms).ceil();
    if !measured_base_f64.is_finite()
        || measured_base_f64 < 0.0
        || measured_base_f64 > u64::MAX as f64
    {
        return Err(GatewayError::ClockUnsynchronized(
            "timedatectl measured uncertainty bound out of range".to_string(),
        ));
    }
    let measured_base_ms = measured_base_f64 as u64;
    let base_half_ms = raw_offset_ms
        .saturating_add(peer_delay_half_ms)
        .saturating_add(TIMEDATECTL_TIMESTAMP_QUANTIZATION_MS)
        .saturating_add(precision_ms)
        .saturating_add(measured_base_ms);
    Ok(TimedatectlSample {
        dest_ts_ms,
        poll_interval_ms: poll_ms,
        base_half_ms,
    })
}

/// Evaluate `timedatectl show` / `timedatectl show-timesync` output against explicit wall-clock
/// and suspend-aware boot-clock readings and a per-clock monotonic anchor.
///
/// When `DestinationTimestamp` matches the anchored exchange, enforces a suspend-aware boot-clock
/// vs wall-clock discontinuity check (failing closed on forward/backward wall steps or backward
/// boot clock) and anchors the returned UTC interval to `anchor.observed_wall_ms + boot_elapsed_ms`
/// widened by `err_local_ms(boot_elapsed_ms, max_slew_ppm)` rather than trusting a stepped wall
/// clock. When `DestinationTimestamp` is new, validates freshness and records a new anchor.
fn evaluate_timedatectl_timesync(
    show_text: &str,
    timesync_text: &str,
    now_wall_ms: u64,
    now_boottime_ms: u64,
    max_slew_ppm: u64,
    anchor: &mut Option<TimedatectlAnchor>,
) -> Result<UtcInterval> {
    let sample = parse_timedatectl_timesync_sample(show_text, timesync_text)?;
    if let Some(prev) = *anchor
        && prev.dest_ts_ms == sample.dest_ts_ms
    {
        let Some(boot_elapsed_ms) = now_boottime_ms.checked_sub(prev.observed_boottime_ms) else {
            return Err(GatewayError::ClockUnsynchronized(
                "boot clock moved backward relative to anchored timedatectl NTPMessage".to_string(),
            ));
        };
        let boot_slew_ms = err_local_ms(boot_elapsed_ms, max_slew_ppm).map_err(|_| {
            GatewayError::ClockUnsynchronized("timedatectl anchor slew bound overflow".to_string())
        })?;
        let wall_delta_ms = i128::from(now_wall_ms) - i128::from(prev.observed_wall_ms);
        let discrepancy_ms = wall_delta_ms.abs_diff(i128::from(boot_elapsed_ms));
        let max_allowed_step_ms =
            u128::from(boot_slew_ms.saturating_add(SYNC_FILE_STEP_TOLERANCE_MS));
        if discrepancy_ms > max_allowed_step_ms {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "wall-clock step detected against anchored timedatectl NTPMessage (wall_delta_ms={wall_delta_ms}, boot_elapsed_ms={boot_elapsed_ms}, max_allowed_diff_ms={max_allowed_step_ms})"
            )));
        }
        let wall_age_ms = now_wall_ms.saturating_sub(sample.dest_ts_ms);
        let boot_total_age_ms = prev.initial_age_ms.saturating_add(boot_elapsed_ms);
        let effective_age_ms = wall_age_ms.max(boot_total_age_ms);
        if effective_age_ms > sample.poll_interval_ms {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "timedatectl NTPMessage is stale (age_ms={effective_age_ms} > poll_interval_ms={})",
                sample.poll_interval_ms
            )));
        }
        let anchored_now_ms = prev.observed_wall_ms.saturating_add(boot_elapsed_ms);
        let total_half_ms = prev.anchored_half_ms.saturating_add(boot_slew_ms);
        return Ok(UtcInterval::centered(anchored_now_ms, total_half_ms));
    }

    if sample.dest_ts_ms > now_wall_ms {
        let ahead_ms = sample.dest_ts_ms - now_wall_ms;
        if ahead_ms > TIMEDATECTL_FUTURE_TOLERANCE_MS {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "wall clock stepped backward relative to NTPMessage DestinationTimestamp (ahead_ms={ahead_ms})"
            )));
        }
    }
    let age_ms = now_wall_ms.saturating_sub(sample.dest_ts_ms);
    if age_ms > sample.poll_interval_ms {
        return Err(GatewayError::ClockUnsynchronized(format!(
            "timedatectl NTPMessage is stale (age_ms={age_ms} > poll_interval_ms={})",
            sample.poll_interval_ms
        )));
    }
    let sample_drift_ms = err_local_ms(age_ms, max_slew_ppm).map_err(|_| {
        GatewayError::ClockUnsynchronized("timedatectl sample age slew bound overflow".to_string())
    })?;
    let anchored_half_ms = sample.base_half_ms.saturating_add(sample_drift_ms);
    *anchor = Some(TimedatectlAnchor {
        dest_ts_ms: sample.dest_ts_ms,
        observed_boottime_ms: now_boottime_ms,
        observed_wall_ms: now_wall_ms,
        anchored_half_ms,
        initial_age_ms: age_ms,
    });
    Ok(UtcInterval::centered(now_wall_ms, anchored_half_ms))
}

/// Probe `timedatectl show` (timedated) and `timedatectl show-timesync` (timesyncd) on systemd
/// hosts, anchoring each `NTPMessage` `DestinationTimestamp` to the suspend-aware boot clock.
fn probe_timedatectl_interval(
    anchor: &Mutex<Option<TimedatectlAnchor>>,
    max_slew_ppm: u64,
) -> Result<Option<UtcInterval>> {
    let show_output = match Command::new("timedatectl")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args(["show", "-p", "NTPSynchronized"])
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "failed to execute timedatectl: {err}"
            )));
        }
    };
    if !show_output.status.success() {
        return Err(GatewayError::ClockUnsynchronized(
            "timedatectl show exited non-zero".to_string(),
        ));
    }
    let timesync_output = Command::new("timedatectl")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args([
            "show-timesync",
            "-p",
            "RootDistanceMaxUSec",
            "-p",
            "PollIntervalUSec",
            "-p",
            "NTPMessage",
        ])
        .output()
        .map_err(|err| {
            GatewayError::ClockUnsynchronized(format!(
                "failed to execute timedatectl show-timesync: {err}"
            ))
        })?;
    if !timesync_output.status.success() {
        return Err(GatewayError::ClockUnsynchronized(
            "timedatectl show-timesync exited non-zero".to_string(),
        ));
    }
    let now_boottime_ms = SystemClock::current_boottime_ms()?;
    let now_wall_ms = SystemClock::current_unix_ms()?;
    let show_text = String::from_utf8_lossy(&show_output.stdout);
    let timesync_text = String::from_utf8_lossy(&timesync_output.stdout);
    let mut anchor_guard = anchor.lock().map_err(|_| {
        GatewayError::ClockUnsynchronized("timedatectl anchor lock poisoned".to_string())
    })?;
    let interval = evaluate_timedatectl_timesync(
        &show_text,
        &timesync_text,
        now_wall_ms,
        now_boottime_ms,
        max_slew_ppm,
        &mut anchor_guard,
    )?;
    Ok(Some(interval))
}

impl ClockSource for SystemClock {
    fn utc_interval(&self) -> Result<UtcInterval> {
        match &self.mode {
            SystemClockMode::HostNtp => self.probe_host_ntp(),
            SystemClockMode::SyncFile { path, max_age_ms } => {
                let current_boot_id = Self::current_boot_id()?;
                let started = std::time::Instant::now();
                let now_boottime_ms = Self::current_boottime_ms()?;
                let now_unix_ms = Self::current_unix_ms()?;
                let mut interval = Self::probe_sync_file_at(
                    path,
                    *max_age_ms,
                    self.max_slew_ppm,
                    now_unix_ms,
                    now_boottime_ms,
                    &current_boot_id,
                )?;
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let elapsed_slew = err_local_ms(elapsed_ms, self.max_slew_ppm).unwrap_or(u64::MAX);
                interval.lo_ms = interval
                    .lo_ms
                    .saturating_sub(elapsed_ms)
                    .saturating_sub(elapsed_slew);
                interval.hi_ms = interval
                    .hi_ms
                    .saturating_add(elapsed_ms)
                    .saturating_add(elapsed_slew);
                Ok(interval)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedSample {
    interval: UtcInterval,
    observed_mono: std::time::Instant,
    observed_wall_ms: u64,
}

/// Non-blocking cached clock wrapper driven by a background refresher thread so the async
/// HTTP reactor never blocks on synchronous OS clock probes.
///
/// Fails closed with `ClockUnsynchronized` when no fresh sample is available, when the
/// last probe exceeded `max_age_ms`, or when a host suspend / wall-clock discontinuity is
/// detected between monotonic and wall-clock elapsed time.
pub struct CachedClock {
    sample: std::sync::Arc<Mutex<std::result::Result<CachedSample, String>>>,
    max_age_ms: u64,
    max_slew_ppm: u64,
    max_discontinuity_ms: u64,
}

impl CachedClock {
    /// Start a background refresher thread probing `inner` every `refresh_interval` until
    /// `shutdown` becomes true.
    pub fn spawn(
        inner: std::sync::Arc<dyn ClockSource>,
        refresh_interval: std::time::Duration,
        max_age_ms: u64,
        max_slew_ppm: u64,
        shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::sync::Arc<Self> {
        let capture = move || {
            let mono_before = std::time::Instant::now();
            let wall_before = SystemClock::current_unix_ms()?;
            let interval = inner.utc_interval()?;
            let mono_after = std::time::Instant::now();
            let wall_after = SystemClock::current_unix_ms()?;
            let mono_acq_ms = u64::try_from(
                mono_after
                    .saturating_duration_since(mono_before)
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);
            let Some(wall_acq_ms) = wall_after.checked_sub(wall_before) else {
                return Err(GatewayError::ClockUnsynchronized(
                    "wall clock moved backward during synchronization probe".to_string(),
                ));
            };
            if wall_acq_ms.abs_diff(mono_acq_ms) > 1_000 {
                return Err(GatewayError::ClockUnsynchronized(format!(
                    "clock discontinuity during probe (wall_acq_ms={wall_acq_ms}, mono_acq_ms={mono_acq_ms})"
                )));
            }
            let acq_hi_ms = mono_acq_ms.max(wall_acq_ms);
            let acq_slew = err_local_ms(acq_hi_ms, max_slew_ppm).unwrap_or(u64::MAX);
            let widened = UtcInterval::new(
                interval
                    .lo_ms
                    .saturating_sub(acq_hi_ms)
                    .saturating_sub(acq_slew),
                interval
                    .hi_ms
                    .saturating_add(acq_hi_ms)
                    .saturating_add(acq_slew),
            );
            Ok(CachedSample {
                interval: widened,
                observed_mono: mono_before,
                observed_wall_ms: wall_before,
            })
        };
        let initial = capture().map_err(|e| e.to_string());
        let sample = std::sync::Arc::new(Mutex::new(initial));
        let bg_sample = std::sync::Arc::clone(&sample);
        std::thread::spawn(move || {
            while !shutdown.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(refresh_interval);
                if shutdown.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let next = capture().map_err(|e| e.to_string());
                if let Ok(mut guard) = bg_sample.lock() {
                    *guard = next;
                }
            }
        });
        std::sync::Arc::new(Self {
            sample,
            max_age_ms,
            max_slew_ppm,
            max_discontinuity_ms: 1_000,
        })
    }

    /// Evaluate a cached sample against explicit monotonic and wall-clock observations,
    /// failing closed on staleness, backward wall jumps, or suspend discontinuities,
    /// and conservatively widening `[lo_ms, hi_ms]` across any permitted mono/wall discrepancy.
    pub fn evaluate_sample(
        interval: UtcInterval,
        observed_wall_ms: u64,
        mono_age_ms: u64,
        now_wall_ms: u64,
        max_age_ms: u64,
        max_slew_ppm: u64,
        max_discontinuity_ms: u64,
    ) -> Result<UtcInterval> {
        let Some(wall_age_ms) = now_wall_ms.checked_sub(observed_wall_ms) else {
            return Err(GatewayError::ClockUnsynchronized(
                "wall clock moved backward since last synchronization sample".to_string(),
            ));
        };
        if wall_age_ms.abs_diff(mono_age_ms) > max_discontinuity_ms {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "clock discontinuity or host suspend detected (wall_age_ms={wall_age_ms}, mono_age_ms={mono_age_ms})"
            )));
        }
        let lo_age_ms = mono_age_ms.min(wall_age_ms);
        let hi_age_ms = mono_age_ms.max(wall_age_ms);
        if hi_age_ms > max_age_ms {
            return Err(GatewayError::ClockUnsynchronized(format!(
                "cached clock sample is stale ({hi_age_ms} ms > {max_age_ms} ms)"
            )));
        }
        let slew = err_local_ms(hi_age_ms, max_slew_ppm).unwrap_or(u64::MAX);
        Ok(UtcInterval::new(
            interval
                .lo_ms
                .saturating_add(lo_age_ms)
                .saturating_sub(slew),
            interval
                .hi_ms
                .saturating_add(hi_age_ms)
                .saturating_add(slew),
        ))
    }
}

impl ClockSource for CachedClock {
    fn utc_interval(&self) -> Result<UtcInterval> {
        let guard = self.sample.lock().map_err(|_| {
            GatewayError::ClockUnsynchronized("cached clock lock poisoned".to_string())
        })?;
        match &*guard {
            Err(reason) => Err(GatewayError::ClockUnsynchronized(reason.clone())),
            Ok(sample) => {
                let mono_age_ms =
                    u64::try_from(sample.observed_mono.elapsed().as_millis()).unwrap_or(u64::MAX);
                let now_wall_ms = SystemClock::current_unix_ms()?;
                Self::evaluate_sample(
                    sample.interval,
                    sample.observed_wall_ms,
                    mono_age_ms,
                    now_wall_ms,
                    self.max_age_ms,
                    self.max_slew_ppm,
                    self.max_discontinuity_ms,
                )
            }
        }
    }
}

/// Deterministic clock for tests and fault injection (clock skew, wide uncertainty, sync loss).
#[derive(Debug)]
pub struct TestClock {
    state: Mutex<std::result::Result<UtcInterval, String>>,
}

impl TestClock {
    pub fn new(interval: UtcInterval) -> Self {
        Self {
            state: Mutex::new(Ok(interval)),
        }
    }

    pub fn set(&self, interval: UtcInterval) {
        *self.state.lock().expect("test clock mutex") = Ok(interval);
    }

    pub fn set_unsynchronized(&self, reason: impl Into<String>) {
        *self.state.lock().expect("test clock mutex") = Err(reason.into());
    }

    pub fn advance_ms(&self, delta_ms: u64) {
        let mut guard = self.state.lock().expect("test clock mutex");
        if let Ok(interval) = guard.as_mut() {
            interval.lo_ms = interval.lo_ms.saturating_add(delta_ms);
            interval.hi_ms = interval.hi_ms.saturating_add(delta_ms);
        }
    }
}

impl ClockSource for TestClock {
    fn utc_interval(&self) -> Result<UtcInterval> {
        match &*self.state.lock().expect("test clock mutex") {
            Ok(interval) => Ok(*interval),
            Err(reason) => Err(GatewayError::ClockUnsynchronized(reason.clone())),
        }
    }
}

#[cfg(test)]
mod timedatectl_tests {
    use super::*;
    use crate::config::DEFAULT_MAX_CLOCK_WIDTH_MS;
    const HOST_CLOCK_MIN_SLEW_PPM: u64 = 100_500;

    fn parse_timedatectl_timesync_half_uncertainty_ms(
        show_text: &str,
        timesync_text: &str,
        now_ms: u64,
        max_slew_ppm: u64,
    ) -> Result<u64> {
        let mut anchor = None;
        let interval = evaluate_timedatectl_timesync(
            show_text,
            timesync_text,
            now_ms,
            100_000,
            max_slew_ppm,
            &mut anchor,
        )?;
        Ok(interval.width_ms().expect("non-inverted interval") / 2)
    }

    #[test]
    fn parses_systemd_utc_timestamps_including_leap_years() {
        assert_eq!(
            parse_systemd_utc_timestamp_ms("Thu 1970-01-01 00:00:00 UTC"),
            Some(0)
        );
        assert_eq!(
            parse_systemd_utc_timestamp_ms("Tue 2000-02-29 12:34:56 UTC"),
            Some((11_016 * 86_400 + 12 * 3_600 + 34 * 60 + 56) * 1_000)
        );
        assert_eq!(
            parse_systemd_utc_timestamp_ms("Thu 2024-02-29 00:00:00.25 UTC"),
            Some(1_709_164_800_250)
        );
        assert_eq!(
            parse_systemd_utc_timestamp_ms("2026-12-10 02:30:00 UTC"),
            parse_systemd_utc_timestamp_ms("Thu 2026-12-10 02:30:00 UTC")
        );
        // Reject non-leap Feb 29, non-UTC timezone, invalid dates, pre-epoch.
        assert_eq!(
            parse_systemd_utc_timestamp_ms("Sun 2026-02-29 00:00:00 UTC"),
            None
        );
        assert_eq!(
            parse_systemd_utc_timestamp_ms("Mon 2100-02-29 00:00:00 UTC"),
            None
        );
        assert_eq!(
            parse_systemd_utc_timestamp_ms("Thu 2026-12-10 02:30:00 PST"),
            None
        );
        assert_eq!(
            parse_systemd_utc_timestamp_ms("Wed 1969-12-31 23:59:59 UTC"),
            None
        );
    }

    #[test]
    fn host_ntp_falls_back_to_timedatectl_when_chronyc_errors() {
        let fallback_interval = UtcInterval::centered(1_700_000_000_000, 248);
        let interval = select_host_ntp_interval(
            || {
                Err(GatewayError::ClockUnsynchronized(
                    "chronyc tracking exited non-zero".to_string(),
                ))
            },
            || Ok(Some(fallback_interval)),
        )
        .expect("stopped chronyd must fall back to timedatectl");
        assert_eq!(interval, fallback_interval);

        let err = select_host_ntp_interval(
            || {
                Err(GatewayError::ClockUnsynchronized(
                    "chronyc tracking exited non-zero".to_string(),
                ))
            },
            || {
                Err(GatewayError::ClockUnsynchronized(
                    "timedatectl reports NTPSynchronized=no".to_string(),
                ))
            },
        )
        .expect_err("failing both chronyc and timedatectl must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("chronyc"),
            "combined error must mention chronyc: {msg}"
        );
        assert!(
            msg.contains("timedatectl"),
            "combined error must mention timedatectl: {msg}"
        );
    }

    #[test]
    fn parses_synchronized_systemd_timesyncd_output_conservatively() {
        let show = "NTPSynchronized=yes\n";
        let timesync = concat!(
            "RootDistanceMaxUSec=5s\n",
            "PollIntervalUSec=1min 4s\n",
            "NTPMessage={ Leap=0, Version=4, Mode=4, Stratum=2, Precision=-25, ",
            "RootDelay=12.345ms, RootDispersion=15.678ms, Reference=C0A80101, ",
            "OriginateTimestamp=Thu 2026-12-10 02:30:00 UTC, ReceiveTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "TransmitTimestamp=Thu 2026-12-10 02:30:00 UTC, DestinationTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "Ignored=no, PacketCount=12, Jitter=1.250ms }\n",
        );
        let dest_ts_ms = parse_systemd_utc_timestamp_ms("Thu 2026-12-10 02:30:00 UTC").unwrap();
        let now_ms = dest_ts_ms + 2_000;
        let bound = parse_timedatectl_timesync_half_uncertainty_ms(
            show,
            timesync,
            now_ms,
            HOST_CLOCK_MIN_SLEW_PPM,
        )
        .expect("synchronized timesyncd output must produce a conservative bound");
        // offset=0 + peer_delay_half=0 + quantization=1000ms + precision(-25)=1ms +
        // ceil(12.345 / 2 + 15.678 + 1.250)=24ms + err_local(2000ms, 100_500ppm)
        let expected_drift = err_local_ms(2_000, HOST_CLOCK_MIN_SLEW_PPM).unwrap();
        assert_eq!(bound, 1_000 + 1 + 24 + expected_drift);
        assert!(
            bound * 2 <= DEFAULT_MAX_CLOCK_WIDTH_MS,
            "representative synchronized timesyncd full width ({} ms) must fit within default max_clock_width_ms ({DEFAULT_MAX_CLOCK_WIDTH_MS} ms)",
            bound * 2
        );
    }

    #[test]
    fn accounts_for_rfc5905_peer_delay_and_local_offset_in_timedatectl_bound() {
        let show = "NTPSynchronized=yes\n";
        let dest_ts_ms = parse_systemd_utc_timestamp_ms("Thu 2026-12-10 02:30:10 UTC").unwrap();
        let now_ms = dest_ts_ms + 2_000;

        // Large asymmetric peer delay: T4 - T1 = 10s, T3 - T2 = 0s -> delta = 10_000ms,
        // peer_delay_half = 5_000ms.
        let large_delay_timesync = concat!(
            "RootDistanceMaxUSec=10s\n",
            "PollIntervalUSec=32s\n",
            "NTPMessage={ Leap=0, Precision=-25, RootDelay=12ms, RootDispersion=15ms, ",
            "OriginateTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "ReceiveTimestamp=Thu 2026-12-10 02:30:05 UTC, ",
            "TransmitTimestamp=Thu 2026-12-10 02:30:05 UTC, ",
            "DestinationTimestamp=Thu 2026-12-10 02:30:10 UTC, ",
            "Ignored=no, Jitter=1ms }\n",
        );
        let delay_bound = parse_timedatectl_timesync_half_uncertainty_ms(
            show,
            large_delay_timesync,
            now_ms,
            HOST_CLOCK_MIN_SLEW_PPM,
        )
        .expect("within 10s RootDistanceMaxUSec, returns widened bound");
        assert!(
            delay_bound >= 5_000,
            "10s peer delay must widen half-uncertainty by >= 5000ms, got {delay_bound}ms"
        );
        assert!(
            delay_bound * 2 > DEFAULT_MAX_CLOCK_WIDTH_MS,
            "10s peer delay full width ({} ms) must exceed DEFAULT_MAX_CLOCK_WIDTH_MS ({DEFAULT_MAX_CLOCK_WIDTH_MS} ms)",
            delay_bound * 2
        );
        // Same exchange with default 5s RootDistanceMaxUSec fails closed directly because
        // peer_delay_half (5000ms) + root_distance (21ms) > 5000ms.
        let capped_delay_timesync =
            large_delay_timesync.replace("RootDistanceMaxUSec=10s", "RootDistanceMaxUSec=5s");
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                show,
                &capped_delay_timesync,
                now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));

        // Large local clock offset: T2 = T1 + 4s, T3 = T4 + 4s (T1 = T4 = 02:30:10, T2 = T3 = 02:30:14)
        // -> delta = 0ms, |theta| = 4_000ms.
        let large_offset_timesync = concat!(
            "RootDistanceMaxUSec=5s\n",
            "PollIntervalUSec=32s\n",
            "NTPMessage={ Leap=0, Precision=-25, RootDelay=12ms, RootDispersion=15ms, ",
            "OriginateTimestamp=Thu 2026-12-10 02:30:10 UTC, ",
            "ReceiveTimestamp=Thu 2026-12-10 02:30:14 UTC, ",
            "TransmitTimestamp=Thu 2026-12-10 02:30:14 UTC, ",
            "DestinationTimestamp=Thu 2026-12-10 02:30:10 UTC, ",
            "Ignored=no, Jitter=1ms }\n",
        );
        let offset_bound = parse_timedatectl_timesync_half_uncertainty_ms(
            show,
            large_offset_timesync,
            now_ms,
            HOST_CLOCK_MIN_SLEW_PPM,
        )
        .expect("large offset produces widened bound");
        assert!(
            offset_bound >= 4_000,
            "4s local offset must widen half-uncertainty by >= 4000ms, got {offset_bound}ms"
        );
        assert!(
            offset_bound * 2 > DEFAULT_MAX_CLOCK_WIDTH_MS,
            "4s local offset full width ({} ms) must exceed DEFAULT_MAX_CLOCK_WIDTH_MS ({DEFAULT_MAX_CLOCK_WIDTH_MS} ms)",
            offset_bound * 2
        );
    }

    #[test]
    fn rejects_unsynchronized_stale_ignored_or_stepped_systemd_timesyncd_output() {
        let dest_ts_ms = parse_systemd_utc_timestamp_ms("Thu 2026-12-10 02:30:00 UTC").unwrap();
        let fresh_now_ms = dest_ts_ms + 2_000;
        let valid_timesync = concat!(
            "RootDistanceMaxUSec=5s\n",
            "PollIntervalUSec=32s\n",
            "NTPMessage={ Leap=0, Precision=-25, RootDelay=12ms, RootDispersion=15ms, ",
            "OriginateTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "ReceiveTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "TransmitTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "DestinationTimestamp=Thu 2026-12-10 02:30:00 UTC, Ignored=no, Jitter=1ms }\n",
        );
        assert!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                valid_timesync,
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            )
            .is_ok()
        );

        // NTPSynchronized=no
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=no\n",
                valid_timesync,
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Empty NTPMessage
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                "RootDistanceMaxUSec=5s\nPollIntervalUSec=32s\nNTPMessage={}\n",
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Stale DestinationTimestamp (missed polls: age 33s > PollIntervalUSec 32s)
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                valid_timesync,
                dest_ts_ms + 33_000,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Wall clock stepped backward (DestinationTimestamp > now_ms + 1000ms)
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                valid_timesync,
                dest_ts_ms - 1_500,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Ignored=yes
        let ignored_timesync = valid_timesync.replace("Ignored=no", "Ignored=yes");
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                &ignored_timesync,
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Leap=3 (unsynchronized)
        let leap3_timesync = valid_timesync.replace("Leap=0", "Leap=3");
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                &leap3_timesync,
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Root distance exceeds RootDistanceMaxUSec
        let wide_timesync = valid_timesync.replace("RootDispersion=15ms", "RootDispersion=6s");
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                &wide_timesync,
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Missing OriginateTimestamp / ReceiveTimestamp / TransmitTimestamp / Precision
        for field in [
            "OriginateTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "ReceiveTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "TransmitTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "Precision=-25, ",
        ] {
            let missing_field = valid_timesync.replace(field, "");
            assert!(
                matches!(
                    parse_timedatectl_timesync_half_uncertainty_ms(
                        "NTPSynchronized=yes\n",
                        &missing_field,
                        fresh_now_ms,
                        HOST_CLOCK_MIN_SLEW_PPM,
                    ),
                    Err(GatewayError::ClockUnsynchronized(_))
                ),
                "missing `{field}` must fail closed"
            );
        }
        // Positive Precision fails closed
        let positive_precision = valid_timesync.replace("Precision=-25", "Precision=1");
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                &positive_precision,
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        // Invalid negative peer delay (< -2000ms): T3 - T2 = 3s while T4 - T1 = 0s -> -3000ms
        let neg_delay = valid_timesync.replace(
            "TransmitTimestamp=Thu 2026-12-10 02:30:00 UTC",
            "TransmitTimestamp=Thu 2026-12-10 02:30:03 UTC",
        );
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                &neg_delay,
                fresh_now_ms,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
    }

    #[test]
    fn timedatectl_anchor_fails_closed_on_forward_wall_step_and_recovers_on_fresh_exchange() {
        let show = "NTPSynchronized=yes\n";
        let initial_timesync = concat!(
            "RootDistanceMaxUSec=5s\n",
            "PollIntervalUSec=32s\n",
            "NTPMessage={ Leap=0, Precision=-25, RootDelay=12ms, RootDispersion=15ms, ",
            "OriginateTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "ReceiveTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "TransmitTimestamp=Thu 2026-12-10 02:30:00 UTC, ",
            "DestinationTimestamp=Thu 2026-12-10 02:30:00 UTC, Ignored=no, Jitter=1ms }\n",
        );
        let dest_ts_ms = parse_systemd_utc_timestamp_ms("Thu 2026-12-10 02:30:00 UTC").unwrap();
        let wall_t0 = dest_ts_ms + 500;
        let boot_b0 = 1_000_000_u64;
        let mut anchor = None;

        // 1. Observe a fresh NTPMessage at wall=T, boot=B -> establishes monotonic anchor.
        let initial = evaluate_timedatectl_timesync(
            show,
            initial_timesync,
            wall_t0,
            boot_b0,
            HOST_CLOCK_MIN_SLEW_PPM,
            &mut anchor,
        )
        .expect("fresh NTPMessage must succeed and record anchor");
        let saved_anchor = anchor.expect("anchor must be populated");
        assert_eq!(saved_anchor.dest_ts_ms, dest_ts_ms);
        assert_eq!(saved_anchor.observed_wall_ms, wall_t0);
        assert_eq!(saved_anchor.observed_boottime_ms, boot_b0);
        assert_eq!(
            initial,
            UtcInterval::centered(wall_t0, saved_anchor.anchored_half_ms)
        );

        // 2. Normal monotonic progression (+50ms wall, +50ms boot) stays anchored to boot clock.
        let progressed = evaluate_timedatectl_timesync(
            show,
            initial_timesync,
            wall_t0 + 50,
            boot_b0 + 50,
            HOST_CLOCK_MIN_SLEW_PPM,
            &mut anchor,
        )
        .expect("consistent wall/boot progression must succeed");
        let expected_slew = err_local_ms(50, HOST_CLOCK_MIN_SLEW_PPM).unwrap();
        assert_eq!(
            progressed,
            UtcInterval::centered(wall_t0 + 50, saved_anchor.anchored_half_ms + expected_slew)
        );

        // 3. Forward wall-clock step (+2000ms wall while boot advances only +50ms) with the SAME
        // DestinationTimestamp (< PollIntervalUSec) MUST fail closed instead of shifting forward!
        let step_err = evaluate_timedatectl_timesync(
            show,
            initial_timesync,
            wall_t0 + 2_000,
            boot_b0 + 50,
            HOST_CLOCK_MIN_SLEW_PPM,
            &mut anchor,
        )
        .expect_err("2s forward wall step against anchored NTPMessage must fail closed");
        assert!(
            matches!(step_err, GatewayError::ClockUnsynchronized(ref msg) if msg.contains("wall-clock step detected")),
            "expected ClockUnsynchronized wall-clock step error, got: {step_err:?}"
        );
        // Anchor remains intact until a fresh DestinationTimestamp arrives.
        assert_eq!(anchor, Some(saved_anchor));

        // Backward boot clock against the anchored exchange also fails closed.
        let backward_boot_err = evaluate_timedatectl_timesync(
            show,
            initial_timesync,
            wall_t0 + 50,
            boot_b0 - 1,
            HOST_CLOCK_MIN_SLEW_PPM,
            &mut anchor,
        )
        .expect_err("backward boot clock must fail closed");
        assert!(matches!(
            backward_boot_err,
            GatewayError::ClockUnsynchronized(_)
        ));

        // 4. Receive a fresh NTPMessage with a newer DestinationTimestamp after the step ->
        // re-anchors and recovers cleanly.
        let fresh_timesync = concat!(
            "RootDistanceMaxUSec=5s\n",
            "PollIntervalUSec=32s\n",
            "NTPMessage={ Leap=0, Precision=-25, RootDelay=12ms, RootDispersion=15ms, ",
            "OriginateTimestamp=Thu 2026-12-10 02:30:05 UTC, ",
            "ReceiveTimestamp=Thu 2026-12-10 02:30:05 UTC, ",
            "TransmitTimestamp=Thu 2026-12-10 02:30:05 UTC, ",
            "DestinationTimestamp=Thu 2026-12-10 02:30:05 UTC, Ignored=no, Jitter=1ms }\n",
        );
        let new_dest_ts_ms = parse_systemd_utc_timestamp_ms("Thu 2026-12-10 02:30:05 UTC").unwrap();
        let wall_t2 = new_dest_ts_ms + 200;
        let boot_b2 = boot_b0 + 5_000;
        let recovered = evaluate_timedatectl_timesync(
            show,
            fresh_timesync,
            wall_t2,
            boot_b2,
            HOST_CLOCK_MIN_SLEW_PPM,
            &mut anchor,
        )
        .expect("fresh NTPMessage with newer DestinationTimestamp must recover cleanly");
        let new_anchor = anchor.expect("new anchor must be recorded");
        assert_eq!(new_anchor.dest_ts_ms, new_dest_ts_ms);
        assert_eq!(new_anchor.observed_wall_ms, wall_t2);
        assert_eq!(new_anchor.observed_boottime_ms, boot_b2);
        assert_eq!(
            recovered,
            UtcInterval::centered(wall_t2, new_anchor.anchored_half_ms)
        );
    }
}
