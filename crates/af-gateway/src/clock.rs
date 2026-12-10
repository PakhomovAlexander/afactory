//! Bounded clock width, contiguous timestamp window `W`, and callback retention horizon math.

use crate::config::DEFAULT_MAX_SLEW_PPM;
use crate::error::{GatewayError, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum permitted non-step sampling skew between wall clock and suspend-aware boot clock
/// beyond conservative slew (`err_local_ms(boot_age_ms, max_slew_ppm)`).
const SYNC_FILE_STEP_TOLERANCE_MS: u64 = 100;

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
/// Requires `observed_boottime_ms` (suspend-aware host boot clock in milliseconds) so stale
/// observations cannot be masked by a subsequent wall-clock step.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncStatusFile {
    synchronized: bool,
    utc_half_uncertainty_ms: u64,
    observed_unix_ms: u64,
    observed_boottime_ms: u64,
}

/// Production host UTC clock source that establishes a live conservative uncertainty bound
/// from either a host-maintained sync status file or host NTP tooling (`chronyc` / `timedatectl`),
/// failing closed whenever synchronization is lost or cannot be verified.
#[derive(Debug, Clone)]
pub struct SystemClock {
    mode: SystemClockMode,
    max_slew_ppm: u64,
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

    /// Evaluate a sync-file observation against explicit wall-clock and suspend-aware boot-clock
    /// readings, failing closed on staleness, unanchored files, backward jumps, or wall-clock steps.
    pub fn probe_sync_file_at(
        path: &Path,
        max_age_ms: u64,
        max_slew_ppm: u64,
        now_unix_ms: u64,
        now_boottime_ms: u64,
    ) -> Result<UtcInterval> {
        validate_max_slew_ppm(max_slew_ppm)?;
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

    fn probe_host_ntp(max_slew_ppm: u64) -> Result<UtcInterval> {
        let started = std::time::Instant::now();
        let half_opt = if let Some(h) = probe_chronyc_half_uncertainty_ms()? {
            Some(h)
        } else {
            probe_timedatectl_half_uncertainty_ms(max_slew_ppm)?
        };
        let Some(probe_half_ms) = half_opt else {
            return Err(GatewayError::ClockUnsynchronized(
                "no verified host NTP uncertainty source (chronyc/timedatectl or --clock-sync-file) is available".to_string(),
            ));
        };
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        // Sample wall clock AFTER the probe and conservatively widen half-uncertainty by the full
        // probe duration plus configured slew over that interval.
        let now_ms = Self::current_unix_ms()?;
        let elapsed_slew = err_local_ms(elapsed_ms, max_slew_ppm).unwrap_or(u64::MAX);
        let total_half_ms = probe_half_ms
            .saturating_add(elapsed_ms)
            .saturating_add(elapsed_slew);
        Ok(UtcInterval::centered(now_ms, total_half_ms))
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
/// integer microseconds) into milliseconds, rounding up conservatively.
fn parse_systemd_duration_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(us) = trimmed.parse::<u64>() {
        return Some(us.div_ceil(1000));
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
    if !matched || !total_ms.is_finite() || total_ms < 0.0 || total_ms > u64::MAX as f64 {
        return None;
    }
    Some(total_ms.ceil() as u64)
}

/// Parse `timedatectl show` (timedated) and `timedatectl show-timesync` (timesyncd) outputs into a
/// conservative UTC half-uncertainty bound in milliseconds.
fn parse_timedatectl_timesync_half_uncertainty_ms(
    show_text: &str,
    timesync_text: &str,
    max_slew_ppm: u64,
) -> Result<u64> {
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
    let mut root_dist_ms: Option<u64> = None;
    let mut poll_interval_ms: Option<u64> = None;
    let mut has_ntp_message = false;
    let mut ntp_jitter_ms: u64 = 0;
    for line in timesync_text.lines() {
        if let Some(v) = line.strip_prefix("RootDistanceMaxUSec=") {
            root_dist_ms = parse_systemd_duration_ms(v);
        } else if let Some(v) = line.strip_prefix("PollIntervalUSec=") {
            poll_interval_ms = parse_systemd_duration_ms(v);
        } else if let Some(v) = line.strip_prefix("NTPMessage=") {
            let trimmed = v.trim();
            if trimmed.starts_with('{') && trimmed.contains("RootDelay=") {
                has_ntp_message = true;
                for part in trimmed.trim_matches(|c| c == '{' || c == '}').split(',') {
                    let part = part.trim();
                    if let Some(j) = part.strip_prefix("Jitter=")
                        && let Some(ms) = parse_systemd_duration_ms(j)
                    {
                        ntp_jitter_ms = ms;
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
    let base_ms = root_dist_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl show-timesync did not report a numeric RootDistanceMaxUSec bound"
                .to_string(),
        )
    })?;
    let poll_ms = poll_interval_ms.ok_or_else(|| {
        GatewayError::ClockUnsynchronized(
            "timedatectl show-timesync did not report PollIntervalUSec".to_string(),
        )
    })?;
    // Account conservatively for drift accumulated up to one full poll interval at max_slew_ppm
    // plus RootDistanceMaxUSec and reported jitter.
    let poll_drift_ms = err_local_ms(poll_ms, max_slew_ppm).map_err(|_| {
        GatewayError::ClockUnsynchronized(
            "timedatectl poll interval slew bound overflow".to_string(),
        )
    })?;
    Ok(base_ms
        .saturating_add(ntp_jitter_ms)
        .saturating_add(poll_drift_ms))
}

/// Probe `timedatectl show` (timedated) and `timedatectl show-timesync` (timesyncd) on systemd
/// hosts.
fn probe_timedatectl_half_uncertainty_ms(max_slew_ppm: u64) -> Result<Option<u64>> {
    let show_output = match Command::new("timedatectl")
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
    let show_text = String::from_utf8_lossy(&show_output.stdout);
    let timesync_text = String::from_utf8_lossy(&timesync_output.stdout);
    let half_ms =
        parse_timedatectl_timesync_half_uncertainty_ms(&show_text, &timesync_text, max_slew_ppm)?;
    Ok(Some(half_ms))
}

impl ClockSource for SystemClock {
    fn utc_interval(&self) -> Result<UtcInterval> {
        match &self.mode {
            SystemClockMode::HostNtp => Self::probe_host_ntp(self.max_slew_ppm),
            SystemClockMode::SyncFile { path, max_age_ms } => {
                let started = std::time::Instant::now();
                let now_boottime_ms = Self::current_boottime_ms()?;
                let now_unix_ms = Self::current_unix_ms()?;
                let mut interval = Self::probe_sync_file_at(
                    path,
                    *max_age_ms,
                    self.max_slew_ppm,
                    now_unix_ms,
                    now_boottime_ms,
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
    const HOST_CLOCK_MIN_SLEW_PPM: u64 = 100_500;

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
        let bound =
            parse_timedatectl_timesync_half_uncertainty_ms(show, timesync, HOST_CLOCK_MIN_SLEW_PPM)
                .expect("synchronized timesyncd output must produce a conservative bound");
        // 5000ms root distance + 2ms jitter (ceil 1.25ms) + err_local(64_000ms, 100_500ppm)
        let expected_drift = err_local_ms(64_000, HOST_CLOCK_MIN_SLEW_PPM).unwrap();
        assert_eq!(bound, 5000 + 2 + expected_drift);
    }

    #[test]
    fn rejects_unsynchronized_or_incomplete_systemd_timesyncd_output() {
        let timesync = "RootDistanceMaxUSec=5s\nPollIntervalUSec=32s\nNTPMessage={ RootDelay=1ms, Jitter=0us }\n";
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=no\n",
                timesync,
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                "RootDistanceMaxUSec=5s\nPollIntervalUSec=32s\nNTPMessage={}\n",
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
        assert!(matches!(
            parse_timedatectl_timesync_half_uncertainty_ms(
                "NTPSynchronized=yes\n",
                "PollIntervalUSec=32s\nNTPMessage={ RootDelay=1ms }\n",
                HOST_CLOCK_MIN_SLEW_PPM,
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));
    }
}
