//! Low-overhead system suspend/resume detection.
//!
//! On Linux, `CLOCK_BOOTTIME` advances during suspend while
//! `CLOCK_MONOTONIC` does not. Comparing their elapsed deltas detects a real
//! suspend without relying on wall-clock time (which may be stepped by NTP or
//! the user). The detector is sampled only when the WM wakes for an event.

use std::time::Duration;

/// Ignore sub-second scheduling/clock noise; a real suspend normally exceeds
/// this by a wide margin.
const SUSPEND_THRESHOLD: Duration = Duration::from_millis(500);

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) struct ResumeDetector {
    last_boottime: Duration,
    last_monotonic: Duration,
}

#[cfg(target_os = "linux")]
impl ResumeDetector {
    pub(crate) fn new() -> Self {
        use rustix::time::ClockId;
        Self {
            last_boottime: clock_duration(ClockId::Boottime),
            last_monotonic: clock_duration(ClockId::Monotonic),
        }
    }

    /// Return true once after a system suspend, then reset the baseline.
    pub(crate) fn resumed(&mut self) -> bool {
        use rustix::time::ClockId;

        let boottime = clock_duration(ClockId::Boottime);
        let monotonic = clock_duration(ClockId::Monotonic);
        let boot_elapsed = boottime.saturating_sub(self.last_boottime);
        let monotonic_elapsed = monotonic.saturating_sub(self.last_monotonic);

        self.last_boottime = boottime;
        self.last_monotonic = monotonic;

        suspend_gap_exceeds_threshold(boot_elapsed, monotonic_elapsed)
    }
}

#[cfg(target_os = "linux")]
fn clock_duration(clock: rustix::time::ClockId) -> Duration {
    let value = rustix::time::clock_gettime(clock);
    // Both clocks are uptime clocks and therefore non-negative. Clamp the
    // fields defensively in case a platform returns an unexpected value.
    let seconds = u64::try_from(value.tv_sec).unwrap_or(0);
    let nanos = u32::try_from(value.tv_nsec).unwrap_or(0).min(999_999_999);
    Duration::new(seconds, nanos)
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub(crate) struct ResumeDetector;

#[cfg(not(target_os = "linux"))]
impl ResumeDetector {
    pub(crate) fn new() -> Self {
        Self
    }

    /// The compositor recovery hook remains available on other Unix targets;
    /// Linux CLOCK_BOOTTIME detection is the implementation used by this WM.
    pub(crate) fn resumed(&mut self) -> bool {
        false
    }
}

fn suspend_gap_exceeds_threshold(boot_elapsed: Duration, monotonic_elapsed: Duration) -> bool {
    boot_elapsed.saturating_sub(monotonic_elapsed) >= SUSPEND_THRESHOLD
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_idle_time_is_not_a_resume() {
        assert!(!suspend_gap_exceeds_threshold(
            Duration::from_secs(15),
            Duration::from_secs(15),
        ));
    }

    #[test]
    fn suspended_time_is_detected_from_boottime_delta() {
        // 42 seconds pass on CLOCK_BOOTTIME, but only 3 seconds on
        // CLOCK_MONOTONIC because the machine slept for 39 seconds.
        assert!(suspend_gap_exceeds_threshold(
            Duration::from_secs(42),
            Duration::from_secs(3),
        ));
    }

    #[test]
    fn sub_threshold_clock_delta_does_not_trigger_recovery() {
        assert!(!suspend_gap_exceeds_threshold(
            Duration::from_millis(1_250),
            Duration::from_millis(1_000),
        ));
    }

    #[test]
    fn monotonic_delta_larger_than_boottime_is_safely_ignored() {
        assert!(!suspend_gap_exceeds_threshold(
            Duration::from_secs(1),
            Duration::from_secs(5),
        ));
    }
}
