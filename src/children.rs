//! Reaping of the children this process launches or inherits.
//!
//! Every child gets its own tiny waiter thread. The thread blocks in
//! `waitpid` for exactly one process, so the exit is collected as soon as the
//! kernel reports it, and it can never steal the status of a child that some
//! other part of the program is waiting for.
//!
//! Inherited children need a separate path. Restarting (`Alt+Shift+R`)
//! re-executes the binary in place: the process ID stays the same, so every
//! program launched before the restart is still a child of the new image, but
//! the new image has no `Child` handle for it. Nobody ever waits for it, and
//! when it exits it stays behind as a zombie until the window manager itself
//! exits.
//!
//! Adoption is therefore SELF-INITIALISING. Waiting for the window manager to
//! call `adopt_inherited_children()` at startup meant it never ran, so every
//! restart leaked zombies. The first `reap()` now performs the adoption, and an
//! owned-PID registry guarantees it can never adopt a child that already has a
//! waiter of its own.
//!
//! CPU discipline: the janitor is a backstop, not the primary reaper. Normal
//! children are collected by their own blocked waiter within milliseconds, so
//! the janitor only has to catch a child whose waiter thread could not be
//! created. It sweeps slowly while nothing is known to be orphaned and only
//! speeds up when that actually happens.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, Once};
use std::thread;
use std::time::Duration;

use rustix::process::{waitpid, Pid, WaitOptions};

/// A waiter thread only blocks in `waitpid`, so it does not need the default
/// two-megabyte stack.
const REAPER_STACK: usize = 128 * 1024;

/// Sweep interval while no child is known to be unwaited.
const JANITOR_INTERVAL: Duration = Duration::from_secs(30);

/// Sweep interval once a waiter thread could not be created. Two consecutive
/// sightings are required before reaping, so an orphan is collected in ~4 s.
const JANITOR_FAST_INTERVAL: Duration = Duration::from_secs(2);

/// Set when a child is known to have no waiter of its own.
static ORPHANS_POSSIBLE: AtomicBool = AtomicBool::new(false);

/// PIDs that already have a dedicated waiter. Adoption skips these, so a child
/// spawned through `reap()` can never be waited on twice. Entries are removed
/// when the waiter finishes, so the set stays bounded by the number of live
/// children rather than growing for the whole session.
///
/// `HashSet::new` is not a `const fn` (it seeds a random hasher), so the set
/// cannot initialise a `static` directly.
static OWNED: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Adoption and the janitor are started at most once per process.
static ADOPTED: Once = Once::new();

fn own(pid: u32) {
    if let Ok(mut owned) = OWNED.lock() {
        owned.insert(pid);
    }
}

fn disown(pid: u32) {
    if let Ok(mut owned) = OWNED.lock() {
        owned.remove(&pid);
    }
}

fn owned_snapshot() -> HashSet<u32> {
    OWNED.lock().map(|owned| owned.clone()).unwrap_or_default()
}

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

/// Read `/proc/<pid>/stat` into a reused buffer. A sweep touches every process
/// on the system; a fresh `String` per entry was steady allocator churn.
fn read_stat(dir: &std::path::Path, buf: &mut String) -> Option<()> {
    buf.clear();
    let mut file = fs::File::open(dir.join("stat")).ok()?;
    file.read_to_string(buf).ok()?;
    Some(())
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

/// Block until one inherited PID is reaped. A PID that is not (or is no
/// longer) our child fails immediately, which is the correct outcome.
fn wait_for_pid(pid: u32) {
    let Some(raw) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    loop {
        match waitpid(Some(raw), WaitOptions::empty()) {
            Err(rustix::io::Errno::INTR) => continue,
            _ => return,
        }
    }
}

fn spawn_pid_reaper(pid: u32) {
    own(pid);
    let spawned = thread::Builder::new()
        .name(format!("dwm-rs-inherited-{pid}"))
        .stack_size(REAPER_STACK)
        .spawn(move || {
            wait_for_pid(pid);
            disown(pid);
        });
    if let Err(error) = spawned {
        disown(pid);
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

/// Collect a zombie without blocking. `NOHANG` means a PID that has been
/// recycled into a still-running child is left alone rather than waited on.
fn reap_now(pid: u32) {
    let Some(raw) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    let _ = waitpid(Some(raw), WaitOptions::NOHANG);
}

/// Start a janitor that catches direct children abandoned by future code.
///
/// Every normal waiter collects its child within milliseconds, so a child that
/// is still a zombie at two consecutive sweeps has nobody waiting for it. The
/// janitor only reaps those, and never one this module owns.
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

                let owned = owned_snapshot();
                let zombies: Vec<u32> = zombie_children_of(std::process::id())
                    .into_iter()
                    .filter(|pid| !owned.contains(pid))
                    .collect();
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

/// Adopt inherited children and start the janitor, at most once per process.
fn ensure_adopted() {
    ADOPTED.call_once(|| {
        let mine = owned_snapshot();
        let inherited: Vec<u32> = children_of(std::process::id())
            .into_iter()
            .filter(|pid| !mine.contains(pid))
            .collect();
        if !inherited.is_empty() {
            tracing::info!(
                "reaping {} inherited child process(es): {inherited:?}",
                inherited.len()
            );
            reap_inherited(inherited);
        }
        start_zombie_janitor();
    });
}

/// Reap every child this process already has. Safe to call explicitly at
/// startup; `reap()` also triggers it lazily, so it is never skipped.
pub fn adopt_inherited_children() {
    ensure_adopted();
}

/// Reap an owned child on a thread of its own.
///
/// `Child` does not wait for the process when it is dropped, so the handle must
/// be kept alive until the kernel reports the exit. If the thread cannot be
/// created the child would be dropped unwaited, so the janitor is told to look
/// for it.
pub fn reap(mut child: Child) {
    let pid = child.id();
    // Register BEFORE adoption so the lazy sweep cannot claim this child too.
    own(pid);
    ensure_adopted();
    let spawned = thread::Builder::new()
        .name(format!("dwm-rs-reaper-{pid}"))
        .stack_size(REAPER_STACK)
        .spawn(move || {
            let _ = child.wait();
            disown(pid);
        });
    if let Err(error) = spawned {
        disown(pid);
        ORPHANS_POSSIBLE.store(true, Ordering::Relaxed);
        tracing::error!(
            "could not start reaper thread for child {pid}: {error}; \
             the janitor will collect it"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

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
        assert!(kids.contains(&child.id()));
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
        // The registry must not grow for the whole session.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && owned_snapshot().contains(&pid) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!owned_snapshot().contains(&pid));
    }

    #[test]
    fn adoption_never_claims_a_child_that_already_has_a_waiter() {
        let mut child = Command::new("sleep").arg("5").spawn().expect("spawn sleep");
        let pid = child.id();
        own(pid);
        let mine = owned_snapshot();
        let adopted: Vec<u32> = children_of(std::process::id())
            .into_iter()
            .filter(|p| !mine.contains(p))
            .collect();
        assert!(!adopted.contains(&pid));
        disown(pid);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn an_inherited_child_is_reaped_by_pid() {
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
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
        wait_for_pid(1);
        wait_for_pid(u32::MAX);
    }
}
