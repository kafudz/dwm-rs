//! Centralized, low-overhead reaping for child processes owned by dwm-rs.
//!
//! Fire-and-forget children are registered with one process-wide worker. On
//! kernels with `pidfd_open`, the worker sleeps in `poll(2)` until a registered
//! process exits; it does not create a thread per application and does not
//! periodically scan `/proc`. On older kernels, only children without a pidfd
//! are checked with a bounded 250 ms `waitpid(WNOHANG)` fallback.
//!
//! The worker always waits for an explicitly registered PID. It never calls
//! `waitpid(-1)`, so it cannot steal the exit status of popup children or
//! synchronous helper commands that are waited by their callers.
//!
//! During an in-place `exec` restart, all worker threads and their descriptors
//! are closed. The new image enumerates its inherited direct children once and
//! registers them with the new worker. The eventfd is CLOEXEC so it is never
//! inherited by launched applications.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::process::Child;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use rustix::event::{eventfd, poll, EventfdFlags, PollFd, PollFlags, Timespec};
use rustix::io::{read, write, Errno};
use rustix::process::{pidfd_open, waitpid, Pid, PidfdFlags, WaitOptions};

const REAPER_STACK: usize = 256 * 1024;

/// Old kernels without pidfd support use a small, bounded fallback interval.
/// This path is not used when pidfds are available.
const FALLBACK_REAP_INTERVAL: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 250_000_000,
};

/// Rare safety wake-up in case an eventfd notification fails unexpectedly.
/// The normal pidfd path is event-driven and wakes immediately.
const REAPER_WAKEUP_FAILSAFE: Timespec = Timespec {
    tv_sec: 30,
    tv_nsec: 0,
};

#[derive(Debug)]
enum ReaperMessage {
    Register { pid: u32, pidfd: Option<OwnedFd> },
}

#[derive(Clone)]
struct ReaperClient {
    sender: Sender<ReaperMessage>,
    wake: Arc<OwnedFd>,
}

struct TrackedChild {
    pid: Pid,
    pidfd: Option<OwnedFd>,
    wait_error_logged: bool,
}

static REAPER: OnceLock<Mutex<Option<ReaperClient>>> = OnceLock::new();

/// Parse `/proc/<pid>/stat` into `(pid, parent_pid)`.
///
/// The `comm` field may contain spaces and parentheses, so fields after it
/// must be parsed from the final `)` rather than with a plain whitespace split.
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

/// Return the PIDs of all direct children of `parent`, including zombies.
/// Used once at startup after an in-place `exec` restart. Entries that
/// vanish mid-scan (process exited) are counted at debug level; other
/// read/parse failures are logged per entry so a restricted /proc setup
/// does not silently lose inherited children.
pub fn children_of(parent: u32) -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        tracing::warn!("could not list /proc to adopt inherited children");
        return Vec::new();
    };

    let mut children = Vec::new();
    let mut stat = String::with_capacity(256);
    let mut vanished = 0u32;
    let mut unreadable = 0u32;
    let mut malformed = 0u32;
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        match read_stat(&entry.path(), &mut stat) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                vanished += 1;
                continue;
            }
            Err(error) => {
                unreadable += 1;
                tracing::warn!(entry = %entry.path().display(), %error, "could not read process stat during inheritance scan");
                continue;
            }
        }
        match parse_stat(&stat) {
            Some((pid, ppid)) => {
                if ppid == parent && pid != parent {
                    children.push(pid);
                }
            }
            None => {
                malformed += 1;
                tracing::warn!(entry = %entry.path().display(), "could not parse process stat during inheritance scan");
            }
        }
    }
    tracing::debug!(
        matched = children.len(),
        vanished,
        unreadable,
        malformed,
        "inheritance scan of /proc complete"
    );
    children.sort_unstable();
    children
}

fn read_stat(path: &std::path::Path, buffer: &mut String) -> io::Result<()> {
    buffer.clear();
    let mut file = fs::File::open(path.join("stat"))?;
    file.read_to_string(buffer)?;
    Ok(())
}

fn reaper_client() -> io::Result<ReaperClient> {
    let slot = REAPER.get_or_init(|| Mutex::new(None));
    let mut slot = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(client) = slot.as_ref() {
        return Ok(client.clone());
    }

    let wake = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?);
    let (sender, receiver) = mpsc::channel();
    let worker_wake = Arc::clone(&wake);
    thread::Builder::new()
        .name("dwm-rs-child-reaper".into())
        .stack_size(REAPER_STACK)
        .spawn(move || reaper_loop(receiver, worker_wake))?;

    let client = ReaperClient { sender, wake };
    *slot = Some(client.clone());
    Ok(client)
}

impl ReaperClient {
    fn register(&self, pid: u32, pidfd: Option<OwnedFd>) -> io::Result<()> {
        self.sender
            .send(ReaperMessage::Register { pid, pidfd })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "child reaper stopped"))?;
        // Once the message is queued, it belongs to the worker. A failed
        // notification must not send the same PID to a second waiter.
        self.notify_worker();
        Ok(())
    }

    fn notify_worker(&self) {
        let value = 1_u64.to_ne_bytes();
        loop {
            match write(self.wake.as_ref(), &value) {
                Ok(8) => return,
                Ok(_) => {
                    tracing::error!("short write while notifying the child reaper");
                    return;
                }
                Err(Errno::INTR) => continue,
                // A saturated eventfd is already readable, so the worker is
                // guaranteed to wake and drain the registration queue.
                Err(Errno::AGAIN) => return,
                Err(error) => {
                    tracing::error!(%error, "could not notify the child reaper; failsafe poll will recover");
                    return;
                }
            }
        }
    }
}

fn pid_from_u32(pid: u32) -> Option<Pid> {
    i32::try_from(pid).ok().and_then(Pid::from_raw)
}

/// Open a stable process reference. Linux marks descriptors returned by
/// `pidfd_open` close-on-exec, so a re-exec or newly launched application
/// cannot inherit and retain another child's pidfd. Unsupported kernels and
/// descriptor limits fall back to bounded `waitpid(WNOHANG)` checks.
fn open_pidfd(pid: u32) -> Option<OwnedFd> {
    let pid = pid_from_u32(pid)?;
    match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => Some(fd),
        Err(error) => {
            tracing::debug!(
                pid = pid.as_raw_pid(),
                %error,
                "pidfd unavailable; using low-frequency waitpid fallback"
            );
            None
        }
    }
}

/// Transfer ownership of a spawned child to the centralized reaper.
///
/// The `Child` handle is retained until registration succeeds. If the worker
/// cannot be contacted, a blocking waiter thread is used as an emergency
/// fallback rather than silently dropping the child and creating a zombie.
pub fn reap(child: Child) {
    let pid = child.id();
    let pidfd = open_pidfd(pid);

    match reaper_client() {
        Ok(client) => match client.register(pid, pidfd) {
            Ok(()) => drop(child),
            Err(error) => {
                tracing::error!(pid, %error, "could not register child with reaper; using waiter fallback");
                fallback_wait(child);
            }
        },
        Err(error) => {
            tracing::error!(pid, %error, "could not initialize child reaper; using waiter fallback");
            fallback_wait(child);
        }
    }
}

/// Wait for an inherited child PID after an in-place `exec` restart.
fn register_inherited(client: &ReaperClient, pid: u32) -> io::Result<()> {
    if pid_from_u32(pid).is_none() {
        tracing::debug!(pid, "skipping inherited child with out-of-range pid");
        return Ok(());
    }
    client.register(pid, open_pidfd(pid))
}

/// Start the worker and register direct children left by the previous image.
/// Must be called before the window manager launches any new processes.
pub fn adopt_inherited_children() -> io::Result<()> {
    let client = reaper_client()?;
    let children = children_of(std::process::id());
    if !children.is_empty() {
        tracing::info!(
            count = children.len(),
            "registering inherited child processes with centralized reaper"
        );
    }
    for pid in children {
        register_inherited(&client, pid)?;
    }
    Ok(())
}

fn fallback_wait(child: Child) {
    // Keep the handle recoverable if thread creation fails. `Builder::spawn`
    // consumes its closure on failure, so the Arc protects the last Child
    // handle and lets this exceptional path wait synchronously.
    let shared = Arc::new(Mutex::new(Some(child)));
    let worker_shared = Arc::clone(&shared);
    match thread::Builder::new()
        .name("dwm-rs-child-reaper-fallback".into())
        .stack_size(REAPER_STACK)
        .spawn(move || {
            if let Some(mut child) = worker_shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = child.wait();
            }
        }) {
        Ok(_) => {}
        Err(error) => {
            tracing::error!(%error, "could not start fallback child waiter; waiting synchronously");
            if let Some(mut child) = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = child.wait();
            }
        }
    }
}

fn reaper_loop(receiver: Receiver<ReaperMessage>, wake: Arc<OwnedFd>) {
    let mut tracked = HashMap::<u32, TrackedChild>::new();

    let mut poll_available = true;
    loop {
        if !poll_available {
            // A persistent poll failure is exceptional. Fall back to a
            // channel wait plus a sleeping WNOHANG sweep, never a hot loop.
            if tracked.is_empty() {
                match receiver.recv() {
                    Ok(message) => insert_registration(message, &mut tracked),
                    Err(_) => return,
                }
            } else {
                match receiver.recv_timeout(std::time::Duration::from_millis(250)) {
                    Ok(message) => insert_registration(message, &mut tracked),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            drain_eventfd(wake.as_ref());
            drain_registrations(&receiver, &mut tracked);
            fallback_wait_cycle(&mut tracked);
            continue;
        }

        // With no tracked children, the worker sleeps in poll until a new
        // registration arrives (with a long failsafe timeout).
        let mut poll_fds = Vec::with_capacity(tracked.len() + 1);
        let mut watched_pids = Vec::with_capacity(tracked.len());
        poll_fds.push(PollFd::new(wake.as_ref(), PollFlags::IN));
        let mut has_fallback_children = false;
        for (&raw_pid, child) in &tracked {
            if let Some(pidfd) = child.pidfd.as_ref() {
                poll_fds.push(PollFd::new(pidfd, PollFlags::IN));
                watched_pids.push(raw_pid);
            } else {
                has_fallback_children = true;
            }
        }

        let timeout = if has_fallback_children {
            Some(&FALLBACK_REAP_INTERVAL)
        } else {
            Some(&REAPER_WAKEUP_FAILSAFE)
        };
        let poll_result = loop {
            match poll(&mut poll_fds, timeout) {
                Err(Errno::INTR) => continue,
                result => break result,
            }
        };

        let ready_for_registration = poll_fds[0].revents().intersects(PollFlags::IN);
        let exited_pids: Vec<u32> = watched_pids
            .iter()
            .enumerate()
            .filter_map(|(index, pid)| (!poll_fds[index + 1].revents().is_empty()).then_some(*pid))
            .collect();
        drop(poll_fds);

        if let Err(error) = poll_result {
            // A poll failure should not strand children. Disable pidfds and
            // continue with the conservative, sleeping fallback path.
            tracing::error!(%error, "child reaper poll failed; switching to bounded waitpid fallback");
            for child in tracked.values_mut() {
                child.pidfd = None;
            }
            poll_available = false;
            continue;
        }

        if ready_for_registration {
            drain_eventfd(wake.as_ref());
            drain_registrations(&receiver, &mut tracked);
        }

        for raw_pid in exited_pids {
            reap_blocking(raw_pid, tracked.remove(&raw_pid));
        }

        // This only touches entries for which pidfd_open was unavailable.
        // On supported kernels the worker spends all idle time blocked in poll.
        if has_fallback_children && poll_result == Ok(0) {
            fallback_wait_cycle(&mut tracked);
        }
    }
}

fn drain_eventfd(fd: &OwnedFd) {
    let mut value = [0_u8; 8];
    loop {
        match read(fd, &mut value) {
            Ok(8) => return,
            Ok(_) => {
                tracing::error!("short read from child reaper eventfd");
                return;
            }
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) => return,
            Err(error) => {
                tracing::error!(%error, "could not drain child reaper eventfd");
                return;
            }
        }
    }
}

fn insert_registration(message: ReaperMessage, tracked: &mut HashMap<u32, TrackedChild>) {
    let ReaperMessage::Register { pid, pidfd } = message;
    let Some(valid_pid) = pid_from_u32(pid) else {
        return;
    };
    tracked.entry(pid).or_insert(TrackedChild {
        pid: valid_pid,
        pidfd,
        wait_error_logged: false,
    });
}

fn drain_registrations(
    receiver: &Receiver<ReaperMessage>,
    tracked: &mut HashMap<u32, TrackedChild>,
) {
    loop {
        match receiver.try_recv() {
            Ok(message) => insert_registration(message, tracked),
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => break,
        }
    }
}

/// Reap immediately after a pidfd becomes readable. That readiness means the
/// referenced task has exited, so the exact-PID wait cannot wait for app work.
fn reap_blocking(raw_pid: u32, child: Option<TrackedChild>) {
    let Some(child) = child else {
        return;
    };
    wait_for_exit(raw_pid, child.pid);
}

fn wait_for_exit(raw_pid: u32, pid: Pid) {
    let mut reported_error = false;
    loop {
        match waitpid(Some(pid), WaitOptions::empty()) {
            Ok(Some(_)) | Err(Errno::CHILD) => {
                tracing::debug!(pid = raw_pid, "reaped child process");
                return;
            }
            Ok(None) | Err(Errno::INTR) => {
                // A blocking wait normally cannot return None; be defensive
                // and avoid spinning if a backend reports it anyway.
                thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => {
                if !reported_error {
                    tracing::warn!(pid = raw_pid, %error, "waiting for exited child failed; retrying");
                    reported_error = true;
                }
                thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// Bounded fallback for children on kernels where `pidfd_open` is unavailable.
fn fallback_wait_cycle(tracked: &mut HashMap<u32, TrackedChild>) {
    let mut finished = Vec::new();
    for (&raw_pid, child) in tracked.iter_mut() {
        if child.pidfd.is_some() {
            continue;
        }
        match waitpid(Some(child.pid), WaitOptions::NOHANG) {
            Ok(Some(_)) | Err(Errno::CHILD) => finished.push(raw_pid),
            Ok(None) | Err(Errno::INTR) => {}
            Err(error) => {
                if !child.wait_error_logged {
                    tracing::warn!(pid = raw_pid, %error, "waitpid fallback encountered an error");
                    child.wait_error_logged = true;
                }
            }
        }
    }
    for pid in finished {
        tracked.remove(&pid);
        tracing::debug!(pid, "reaped child through waitpid fallback");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn wait_until_gone(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !children_of(std::process::id()).contains(&pid) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("child {pid} was not reaped before the deadline");
    }

    #[test]
    fn parses_stat_lines() {
        let stat =
            "339207 (st) Z 663 339207 339207 34817 339207 4228108 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0";
        assert_eq!(parse_stat(stat), Some((339207, 663)));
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
    fn finds_a_real_child_by_parent_pid() {
        let mut child = Command::new("sleep").arg("5").spawn().expect("spawn sleep");
        let pid = child.id();
        let kids = children_of(std::process::id());
        assert!(kids.contains(&pid), "{kids:?} should contain {pid}");
        assert!(!kids.contains(&std::process::id()));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn centralized_reaper_collects_owned_children() {
        let mut pids = Vec::new();
        for _ in 0..64 {
            let child = Command::new("true").spawn().expect("spawn true");
            pids.push(child.id());
            reap(child);
        }
        for pid in pids {
            wait_until_gone(pid);
        }
    }

    #[test]
    fn centralized_reaper_does_not_steal_unregistered_child_status() {
        // The reaper must wait for exact registered PIDs, never waitpid(-1),
        // because popup and synchronous helper children are owned elsewhere.
        let mut caller_owned = Command::new("true")
            .spawn()
            .expect("spawn caller-owned child");

        for _ in 0..16 {
            let detached = Command::new("true").spawn().expect("spawn detached child");
            reap(detached);
        }

        let status = caller_owned.wait().expect("wait for caller-owned child");
        assert!(status.success());
    }

    #[test]
    fn centralized_reaper_collects_inherited_children() {
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        std::mem::forget(child);
        let client = reaper_client().expect("start child reaper");
        register_inherited(&client, pid).expect("register inherited child");
        wait_until_gone(pid);
    }

    #[test]
    fn pid_conversion_rejects_invalid_values() {
        assert!(pid_from_u32(0).is_none());
        assert!(pid_from_u32(u32::MAX).is_none());
    }
}
