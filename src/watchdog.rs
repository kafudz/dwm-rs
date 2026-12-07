//! Stall diagnostics for the main loop.
//!
//! A window manager that hangs leaves no trace: nothing crashes and nothing is
//! logged. The main loop publishes which kind of work it is doing and when it
//! last made progress; a helper thread reports (once per stall) when compositor
//! work has not finished for several seconds. It only logs; it never touches X11 or
//! any state of the window manager, so it cannot add a hang of its own.

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// What the main loop is doing right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    /// Sleeping until X11 input or a deadline. Long silences are normal.
    Idle = 0,
    /// Handling X11 events.
    Events = 1,
    /// Compositor work: rendering, Present, restart.
    Compositor = 2,
}

impl Phase {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Phase::Events,
            2 => Phase::Compositor,
            _ => Phase::Idle,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Events => "handling X11 events",
            Phase::Compositor => "compositor (render, Present or restart)",
        }
    }
}

/// Busy work older than this is reported as a stall.
const STALL_AFTER: Duration = Duration::from_secs(5);
const CHECK_EVERY: Duration = Duration::from_secs(2);

static PHASE: AtomicU8 = AtomicU8::new(0);
/// Milliseconds since `epoch()` at the last phase change.
static SINCE_MS: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Record a phase change. Two relaxed stores; cheap enough for every event.
pub fn enter(phase: Phase) {
    SINCE_MS.store(now_ms(), Ordering::Relaxed);
    PHASE.store(phase as u8, Ordering::Relaxed);
}

/// Whether a phase that started `age` ago counts as a stall. Only compositor
/// work is judged: event handling legitimately runs for a long time inside the
/// pointer-grab loops (moving or resizing a window).
fn is_stalled(phase: Phase, age: Duration) -> bool {
    phase == Phase::Compositor && age >= STALL_AFTER
}

/// Start the reporting thread. Failure to spawn is harmless.
pub fn start() {
    let _ = epoch();
    let _ = std::thread::Builder::new()
        .name("stall-watchdog".into())
        .spawn(|| {
            let mut reported_since = u64::MAX;
            loop {
                std::thread::sleep(CHECK_EVERY);
                let since = SINCE_MS.load(Ordering::Relaxed);
                let phase = Phase::from_u8(PHASE.load(Ordering::Relaxed));
                let age = Duration::from_millis(now_ms().saturating_sub(since));
                if is_stalled(phase, age) && reported_since != since {
                    reported_since = since;
                    tracing::warn!(
                        "main loop has been stuck for {}s while {}",
                        age.as_secs(),
                        phase.name()
                    );
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_long_busy_phases_count_as_stalls() {
        let long = STALL_AFTER + Duration::from_secs(1);
        assert!(is_stalled(Phase::Compositor, long));
        assert!(!is_stalled(Phase::Events, long));
        assert!(!is_stalled(Phase::Idle, long));
        assert!(!is_stalled(Phase::Compositor, Duration::from_millis(50)));
    }
}
