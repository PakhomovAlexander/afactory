//! Monotonic and wall-clock abstraction for deterministic controller scheduling and testing.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Clock source supplying both Unix epoch wall time and a suspend-aware monotonic clock.
///
/// Controller leases, watchdog horizons, and retry backoffs use `now_mono_ms` so wall-clock
/// jumps cannot shorten or invalidate live deadlines, while audit logs and external timestamps
/// use `now_wall_ms`.
pub trait ClockSource: Send + Sync {
    /// Current wall-clock time in Unix epoch milliseconds.
    fn now_wall_ms(&self) -> u64;

    /// Current monotonic (suspend-aware where supported by OS) time in milliseconds.
    fn now_mono_ms(&self) -> u64;
}

/// Production OS-backed clock source.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl SystemClock {
    /// Construct a new OS-backed clock.
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
const fn system_monotonic_clock_id() -> rustix::time::ClockId {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // Linux and Android both support suspend-aware `CLOCK_BOOTTIME` so lease and watchdog
        // horizons continue advancing across host suspend/resume.
        rustix::time::ClockId::Boottime
    }
    #[cfg(target_os = "macos")]
    {
        // macOS `CLOCK_MONOTONIC` advances across system sleep (unlike `CLOCK_UPTIME_RAW`).
        rustix::time::ClockId::Monotonic
    }
}

impl ClockSource for SystemClock {
    fn now_wall_ms(&self) -> u64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }

    fn now_mono_ms(&self) -> u64 {
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        {
            let ts = rustix::time::clock_gettime(system_monotonic_clock_id());
            let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
            let subsec_ms = u64::try_from(ts.tv_nsec).unwrap_or(0) / 1_000_000;
            secs.saturating_mul(1_000).saturating_add(subsec_ms)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            use std::sync::OnceLock;
            use std::time::Instant;
            static ORIGIN: OnceLock<Instant> = OnceLock::new();
            let elapsed = ORIGIN.get_or_init(Instant::now).elapsed();
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TestClockState {
    wall_ms: u64,
    mono_ms: u64,
}

/// Deterministic clock for unit tests and discrete-event simulations.
///
/// Supports independent wall-clock steps (forward or backward) and monotonic progression so
/// tests can exercise NTP slews, suspend/resume gaps, and lease expirations deterministically.
#[derive(Debug)]
pub struct TestClock {
    state: Mutex<TestClockState>,
}

impl TestClock {
    /// Create a new test clock initialized to the given wall and monotonic timestamps.
    pub fn new(wall_ms: u64, mono_ms: u64) -> Self {
        Self {
            state: Mutex::new(TestClockState { wall_ms, mono_ms }),
        }
    }

    /// Advance both wall-clock and monotonic time by `delta_ms`.
    pub fn advance_ms(&self, delta_ms: u64) {
        let mut guard = self.state.lock().expect("test clock poisoned");
        guard.wall_ms = guard.wall_ms.saturating_add(delta_ms);
        guard.mono_ms = guard.mono_ms.saturating_add(delta_ms);
    }

    /// Advance only monotonic time (simulating wall clock frozen or held back).
    pub fn advance_mono_ms(&self, delta_ms: u64) {
        let mut guard = self.state.lock().expect("test clock poisoned");
        guard.mono_ms = guard.mono_ms.saturating_add(delta_ms);
    }

    /// Set wall-clock time arbitrarily (forward or backward jump) without altering monotonic time.
    pub fn set_wall_ms(&self, wall_ms: u64) {
        let mut guard = self.state.lock().expect("test clock poisoned");
        guard.wall_ms = wall_ms;
    }
}

impl ClockSource for TestClock {
    fn now_wall_ms(&self) -> u64 {
        self.state.lock().expect("test clock poisoned").wall_ms
    }

    fn now_mono_ms(&self) -> u64 {
        self.state.lock().expect("test clock poisoned").mono_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clock_supports_independent_wall_and_monotonic_progression() {
        let clock = TestClock::new(1_700_000_000_000, 10_000);
        assert_eq!(clock.now_wall_ms(), 1_700_000_000_000);
        assert_eq!(clock.now_mono_ms(), 10_000);

        clock.advance_ms(5_000);
        assert_eq!(clock.now_wall_ms(), 1_700_000_005_000);
        assert_eq!(clock.now_mono_ms(), 15_000);

        // Simulate backward wall-clock NTP step; monotonic clock must not move backward.
        clock.set_wall_ms(1_699_999_000_000);
        assert_eq!(clock.now_wall_ms(), 1_699_999_000_000);
        assert_eq!(clock.now_mono_ms(), 15_000);

        clock.advance_mono_ms(2_500);
        assert_eq!(clock.now_mono_ms(), 17_500);
    }

    #[test]
    fn system_clock_is_non_decreasing_on_monotonic() {
        let clock = SystemClock::new();
        let t1 = clock.now_mono_ms();
        let t2 = clock.now_mono_ms();
        assert!(t2 >= t1);
        assert!(clock.now_wall_ms() > 0);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert!(matches!(
            system_monotonic_clock_id(),
            rustix::time::ClockId::Boottime
        ));
        #[cfg(target_os = "macos")]
        assert!(matches!(
            system_monotonic_clock_id(),
            rustix::time::ClockId::Monotonic
        ));
    }
}
