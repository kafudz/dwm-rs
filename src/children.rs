//! Reaping of the children this process launches or inherits.
//!
//! Every child gets its own tiny waiter thread. The thread blocks in
//! `waitpid` for exactly one process, so the exit is collected as soon as the
//! kernel reports it, and it can never steal the status of a child that some
//! other part of the program is waiting for. This is the "one reaper per
//! application" model: no shared polling worker that can fall behind a burst
//! of forks, and no polling interval during which an exited application stays
//! `<defunct>`.
//!
//! Inherited children need a separate path. Restarting (`Alt+Shift+R`)
//! re-executes the binary in place: the process ID stays the same, so every
//! program launched before the restart (a terminal, a browser, ...) is still a
//! child of the new image, but the new image has no `Child` handle for it.
//! Nobody ever waits for it, and when it exits it stays behind as a zombie
//! until the window manager itself exits. At startup the new image therefore
//! looks up its existing children in `/proc` and gives each of them a waiter
//! thread of its own. Waiting for specific PIDs (never `waitpid(-1)`) cannot
//! steal the exit status of a child the window manager tracks itself.
//!
//! CPU discipline: the janitor is a *backstop*, not the primary reaper. Normal
//! children are collected by their own blocked waiter within milliseconds, so
//! the janitor only has to catch a child whose waiter thread could not be
//! created. It therefore sweeps slowly while nothing is known to be orphaned
//! and only speeds up when that actually happens.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rustix::process::{waitpid, Pid, WaitOptions};

/// A waiter thread only blocks in `waitpid`, so it does not need the default
/// two-megabyte stack. Keeping it small makes long-lived applications cheap.
const REAPER_STACK: usize = 128 * 1024;

/// Sweep interval while no child is known to be unwaited. The primary reapers
/// are blocked in the kernel, so this only bounds how long a *failed* waiter
/// spawn could leave a zombie behind, and scanning all of `/proc` is not free.
const JANITOR_INTERVAL: Duration = Duration::from_secs(30);

/// Sweep interval once a waiter thread could not be created. Two consecutive
/// sightings are required before reaping, so an orphan is collected in ~4 s.
const JANITOR_FAST_INTERVAL: Duration = Duration::from_secs(2);

/// Set when a child is known to have no waiter of its own. Cleared as soon as
/// a sweep finds no zombies at all.
static ORPHANS_POSSIBLE: AtomicBool = AtomicBool::new(false);

/// Parse `/proc/<pid>/stat` into `(pid, parent_pid)`.
///
/// The format is `pid (comm) state ppid ...`. `comm` is the program name and
/// may itself contain spaces and parentheses, so the fields after it are found
/// by splitting at the **last** `)`.
pub fn parse_stat(stat: &str) -> Option<(u32, u32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close < open {
        return None;
    }
    let pid = stat[..open].trim().parse().ok()?;
    let mut rest = stat[close + 1..].split_whitespace();
    let _state = rest.next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some((pid, ppid))
}

/// Parse the state character and parent PID out of `/proc/<pid>/stat`.
///
/// Uses the same `comm`-aware split as [`parse_stat`]; validating both
/// delimiters keeps a truncated or malformed line from yielding a bogus parent.
fn parse_state_and_parent(stat: &str) -> Option<(char, u32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close < open {
        return None;
    }
    let mut rest = stat[close + 1..].split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some((state, ppid))
}

/// Process IDs of every process whose parent is `parent`, including zombies.
pub fn children_of(parent: u32) -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children = Vec::new();
    let mut stat = String::with_capacity(256);
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if read_stat(&entry.path(), &mut stat).is_none() {
            continue;
        }
        if let Some((pid, ppid)) = parse_stat(&stat) {
            if ppid == parent && pid != parent {
                children.push(pid);
            }
        }
    }
    children.sort_unstable();
    children
}

/// Read `/proc/<pid>/stat` into a reused buffer.
///
/// A sweep touches every process on the system; allocating a fresh `String`
/// per entry made the janitor a steady source of allocator churn.
fn read_stat(dir: &std::path::Path, buf: &mut String) -> Option<()> {
    buf.clear();
    let mut file = fs::File::open(dir.join("stat")).ok()?;
    file.read_to_string(buf).ok()?;
    Some(())
}

/// Process IDs of this process's children that have already exited.
fn zombie_children_of(parent: u32) -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut zombies = Vec::new();
    let mut stat = String::with_capacity(256);
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == parent {
            continue;
        }
        if read_stat(&entry.path(), &mut stat).is_none() {
            continue;
        }
        if let Some((state, ppid)) = parse_state_and_parent(&stat) {
            if ppid == parent && state == 'Z' {
                zombies.push(pid);
            }
        }
    }
    zombies
}

/// Reap an owned child on a thread of its own.
///
/// `Child` does not wait for the process when it is dropped, so the handle
/// must be kept alive until the kernel reports the exit. The waiter thread
/// owns it for exactly that long. Long-running applications keep one blocked
/// thread each; that is the price for a guaranteed, prompt reap.
///
/// If the thread cannot be created the child would otherwise be dropped
/// unwaited, so the janitor is told to look for it.
pub fn reap(mut child: Child) {
    let pid = child.id();
    let spawned = thread::Builder::new()
        .name(format!("dwm-rs-reaper-{pid}"))
        .stack_size(REAPER_STACK)
        .spawn(move || {
            let _ = child.wait();
        });
    if let Err(error) = spawned {
        ORPHANS_POSSIBLE.store(true, Ordering::Relaxed);
        tracing::error!(
            "could not start reaper thread for child {pid}: {error}; \
             the janitor will collect it"
        );
    }
}

/// Block until one inherited PID is reaped. A PID that is not (or is no
/// longer) our child fails immediately, which is the correct outcome.
fn wait_for_pid(pid: u32) {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    loop {
        match waitpid(Some(pid), WaitOptions::empty()) {
            Err(rustix::io::Errno::INTR) => continue,
            _ => return,
        }
    }
}

fn spawn_pid_reaper(pid: u32) {
    let spawned = thread::Builder::new()
        .name(format!("dwm-rs-inherited-{pid}"))
        .stack_size(REAPER_STACK)
        .spawn(move || wait_for_pid(pid));
    if let Err(error) = spawned {
        ORPHANS_POSSIBLE.store(true, Ordering::Relaxed);
        tracing::error!(
            "could not start reaper thread for inherited child {pid}: {error}; \
             the janitor will collect it"
        );
    }
}

/// Give each inherited PID a waiter thread of its own.
pub fn reap_inherited(pids: Vec<u32>) {
    for pid in pids {
        spawn_pid_reaper(pid);
    }
}

/// Collect a zombie without blocking. Used by the safety-net janitor.
///
/// `NOHANG` means a PID that has been recycled into a still-running child is
/// left alone rather than waited on.
fn reap_now(pid: u32) {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    let _ = waitpid(Some(pid), WaitOptions::NOHANG);
}

/// Start a janitor that catches direct children abandoned by future code.
///
/// Every normal waiter collects its child within milliseconds, so a child that
/// is still a zombie at two consecutive sweeps has nobody waiting for it. The
/// janitor only reaps those, which makes it impossible to steal a status that
/// a caller is about to collect. This is a backstop, not the primary reaper.
fn start_zombie_janitor() {
    let spawned = thread::Builder::new()
        .name("dwm-rs-zombie-janitor".into())
        .stack_size(REAPER_STACK)
        .spawn(|| {
            let mut previous = HashSet::<u32>::new();
            loop {
                let interval = if ORPHANS_POSSIBLE.load(Ordering::Relaxed) {
                    JANITOR_FAST_INTERVAL
                } else {
                    JANITOR_INTERVAL
                };
                thread::sleep(interval);

                let zombies = zombie_children_of(std::process::id());
                if zombies.is_empty() {
                    // Nothing outstanding: drop the previous snapshot so a
                    // recycled PID can never be matched against a stale one,
                    // and return to the cheap, slow sweep.
                    previous.clear();
                    ORPHANS_POSSIBLE.store(false, Ordering::Relaxed);
                    continue;
                }
                let current: HashSet<u32> = zombies.into_iter().collect();
                for &pid in previous.intersection(&current) {
                    tracing::warn!("reaping abandoned zombie child {pid}");
                    reap_now(pid);
                }
                previous = current;
            }
        });
    if let Err(error) = spawned {
        tracing::error!("could not start the zombie janitor: {error}");
    }
}

/// Reap every child this process already has. Call once at startup, before
/// anything is launched, so that all children found are inherited ones.
pub fn adopt_inherited_children() {
    let children = children_of(std::process::id());
    if !children.is_empty() {
        tracing::info!(
            "reaping {} inherited child process(es): {children:?}",
            children.len()
        );
        reap_inherited(children);
    }
    start_zombie_janitor();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn wait_until_gone(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !children_of(std::process::id()).contains(&pid) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("child {pid} was never reaped");
    }

    #[test]
    fn parses_stat_lines() {
        let stat =
            "339207 (st) Z 663 339207 339207 34817 339207 4228108 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0";
        assert_eq!(parse_stat(stat), Some((339207, 663)));
        assert_eq!(parse_state_and_parent(stat), Some(('Z', 663)));
    }

    #[test]
    fn stat_parsing_survives_odd_program_names() {
        // A program name can hold spaces and parentheses.
        assert_eq!(parse_stat("42 (my (weird) app) S 7 42 42 0"), Some((42, 7)));
        assert_eq!(parse_stat("42 (a b) R 1 42"), Some((42, 1)));
        assert_eq!(parse_stat(""), None);
        assert_eq!(parse_stat("42 no parens"), None);
        assert_eq!(parse_stat("42 (x) S"), None);
        assert_eq!(parse_stat("x (st) Z 663"), None);
        assert_eq!(parse_stat("42 (st) Z notanumber"), None);
    }

    #[test]
    fn state_parsing_rejects_malformed_lines() {
        // Both delimiters must be present and ordered, exactly as in
        // `parse_stat`; a stray ')' alone must not yield a parent PID.
        assert_eq!(parse_state_and_parent("42 st) Z 663"), None);
        assert_eq!(parse_state_and_parent("42 )st( Z 663"), None);
        assert_eq!(parse_state_and_parent(""), None);
        assert_eq!(parse_state_and_parent("42 (x) Z"), None);
        assert_eq!(parse_state_and_parent("42 (x) Z abc"), None);
    }

    #[test]
    fn finds_a_real_child_by_parent_pid() {
        let mut child = Command::new("sleep").arg("5").spawn().expect("spawn sleep");
        let kids = children_of(std::process::id());
        assert!(
            kids.contains(&child.id()),
            "{kids:?} should contain {}",
            child.id()
        );
        assert!(!kids.contains(&std::process::id()));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn an_owned_child_is_reaped_by_its_own_waiter() {
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        reap(child);
        wait_until_gone(pid);
    }

    #[test]
    fn an_inherited_child_is_reaped_by_pid() {
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        // Forget the handle exactly like a restart does: the process is still
        // ours, but nothing waits for it.
        std::mem::forget(child);
        reap_inherited(vec![pid]);
        wait_until_gone(pid);
    }

    #[test]
    fn janitor_sees_and_collects_a_lonely_zombie() {
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        std::mem::forget(child);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut seen = false;
        while Instant::now() < deadline {
            if zombie_children_of(std::process::id()).contains(&pid) {
                seen = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(seen, "zombie {pid} was not detected");
        reap_now(pid);
        wait_until_gone(pid);
    }

    #[test]
    fn waiting_for_a_stranger_pid_is_harmless() {
        // PID 1 is never our child: waitpid fails immediately and the waiter
        // returns instead of blocking.
        wait_for_pid(1);
        // An impossible PID is also just "done".
        wait_for_pid(u32::MAX);
    }
}
