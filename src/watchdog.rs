//! Stall diagnostics for the main loop.
//!
//! A window manager that hangs leaves no trace: nothing crashes and nothing is
//! logged. The main loop publishes which kind of work it is doing and when it
//! last made progress; a helper thread reports (once per stall) when compositor
//! work has not finished for several seconds. It only logs; it never touches
//! X11 or any state of the window manager, so it cannot add a hang of its own.
//!
//! The phase and its timestamp live in ONE atomic word. Two separate relaxed
//! stores let the watcher read a new phase together with an old timestamp and
//! report a stall that never happened.

use std::sync::atomic::{AtomicU64, Ordering};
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

/// Low two bits hold the phase, the rest holds milliseconds since `epoch()`.
const PHASE_MASK: u64 = 0b11;
const MAX_MS: u64 = u64::MAX >> 2;

/// `(phase, since_ms)` published as a single word, so the watcher can never
/// observe a half-updated pair.
static STATE: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    u64::try_from(epoch().elapsed().as_millis())
        .unwrap_or(MAX_MS)
        .min(MAX_MS)
}

fn pack(phase: Phase, ms: u64) -> u64 {
    (ms.min(MAX_MS) << 2) | (phase as u64 & PHASE_MASK)
}

fn unpack(state: u64) -> (Phase, u64) {
    (Phase::from_u8((state & PHASE_MASK) as u8), state >> 2)
}

/// Record a phase change. One release store; cheap enough for every event.
pub fn enter(phase: Phase) {
    STATE.store(pack(phase, now_ms()), Ordering::Release);
}

/// Refresh the progress timestamp without changing the phase.
///
/// Long compositor work that is still moving (a slow repaint, a restart with
/// backoff) is not a stall; calling this from the work loop keeps the watcher
/// quiet while progress is being made.
pub fn heartbeat() {
    let (phase, _) = unpack(STATE.load(Ordering::Acquire));
    STATE.store(pack(phase, now_ms()), Ordering::Release);
}

/// Whether a phase that started `age` ago counts as a stall. Only compositor
/// work is judged: event handling legitimately runs for a long time inside the
/// pointer-grab loops (moving or resizing a window).
fn is_stalled(phase: Phase, age: Duration) -> bool {
    phase == Phase::Compositor && age >= STALL_AFTER
}

/// Start the reporting thread. Idempotent, and failure to spawn is harmless.
pub fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let _ = epoch();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("stall-watchdog".into())
            .spawn(|| {
                let mut reported_since = u64::MAX;
                loop {
                    std::thread::sleep(CHECK_EVERY);
                    let (phase, since) = unpack(STATE.load(Ordering::Acquire));
                    let age = Duration::from_millis(now_ms().saturating_sub(since));
                    if is_stalled(phase, age) {
                        if reported_since != since {
                            reported_since = since;
                            tracing::warn!(
                                "main loop has been stuck for {}s while {}",
                                age.as_secs(),
                                phase.name()
                            );
                        }
                    } else {
                        // Progress resumed: a later stall must report again.
                        reported_since = u64::MAX;
                    }
                }
            });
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

    #[test]
    fn phase_and_timestamp_round_trip_as_one_word() {
        for phase in [Phase::Idle, Phase::Events, Phase::Compositor] {
            for ms in [0, 1, 1_000, 123_456_789, MAX_MS] {
                assert_eq!(unpack(pack(phase, ms)), (phase, ms));
            }
        }
        // A timestamp beyond the field is clamped, never wrapped into the
        // phase bits.
        assert_eq!(
            unpack(pack(Phase::Compositor, u64::MAX)),
            (Phase::Compositor, MAX_MS)
        );
    }

    #[test]
    fn heartbeat_keeps_the_phase_and_moves_the_timestamp() {
        enter(Phase::Compositor);
        let (_, before) = unpack(STATE.load(Ordering::Acquire));
        std::thread::sleep(Duration::from_millis(2));
        heartbeat();
        let (phase, after) = unpack(STATE.load(Ordering::Acquire));
        assert_eq!(phase, Phase::Compositor);
        assert!(after >= before);
    }
}
