//! Reaping of child processes this process inherited but does not track.
//!
//! The window manager launches programs and keeps a `Child` handle for each
//! one, so it can `waitpid` them when they exit. Restarting (`Alt+Shift+R`)
//! re-executes the binary *in place*: the process ID stays the same, so every
//! program launched before the restart (a terminal, a browser, ...) is still a
//! child of the new image, but the new image has no `Child` handle for it.
//! Nobody ever waits for it, and when it exits it stays behind as a zombie
//! (`<defunct>`) until the window manager itself exits.
//!
//! At startup the new image therefore looks up its existing children in
//! `/proc` and waits for exactly those process IDs on a small background
//! thread. Waiting for specific PIDs (never `waitpid(-1)`) cannot steal the
//! exit status of a child the window manager tracks itself.

use std::fs;
use std::thread;
use std::time::Duration;

use rustix::process::{waitpid, Pid, WaitOptions};

/// How often still-running inherited children are checked.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Parse `/proc/<pid>/stat` into `(pid, parent_pid)`.
///
/// The format is `pid (comm) state ppid ...`. `comm` is the program name and
/// may itself contain spaces and parentheses, so the fields after it are found
/// by splitting at the *last* `)`.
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

/// Process IDs of every process whose parent is `parent`, including zombies.
pub fn children_of(parent: u32) -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children = Vec::new();
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((pid, ppid)) = parse_stat(&stat) {
            if ppid == parent && pid != parent {
                children.push(pid);
            }
        }
    }
    children.sort_unstable();
    children
}

/// One non-blocking wait for `pid`. `true` once there is nothing left to do:
/// the process was reaped, or it is not our child (any more).
fn reaped(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return true;
    };
    match waitpid(Some(pid), WaitOptions::NOHANG) {
        Ok(None) => false,
        Err(rustix::io::Errno::INTR) => false,
        Ok(Some(_)) | Err(_) => true,
    }
}

/// Wait for `pids` on a background thread, reaping each as it exits. The
/// thread ends when the last one is gone.
pub fn reap_in_background(mut pids: Vec<u32>) {
    if pids.is_empty() {
        return;
    }
    let spawned = thread::Builder::new()
        .name("dwm-rs-inherited-reaper".into())
        .spawn(move || loop {
            pids.retain(|&pid| !reaped(pid));
            if pids.is_empty() {
                return;
            }
            thread::sleep(POLL_INTERVAL);
        });
    if let Err(error) = spawned {
        tracing::error!("could not start the inherited-child reaper: {error}");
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
        reap_in_background(children);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_lines() {
        let stat =
            "339207 (st) Z 663 339207 339207 34817 339207 4228108 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0";
        assert_eq!(parse_stat(stat), Some((339207, 663)));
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
    fn finds_a_real_child_by_parent_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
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
    fn waiting_for_a_stranger_pid_is_harmless() {
        // PID 1 is never our child: waitpid fails, which counts as done.
        assert!(reaped(1));
        // An impossible PID is also just "done".
        assert!(reaped(u32::MAX));
    }

    #[test]
    fn a_finished_child_is_reaped_and_leaves_no_zombie() {
        use std::process::Command;
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        // Forget the Child handle exactly like a restart does: the process is
        // still ours, but nothing waits for it.
        std::mem::forget(child);
        let mut done = false;
        for _ in 0..200 {
            if reaped(pid) {
                done = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(done, "child {pid} was never reaped");
        // Once reaped it is gone from /proc.
        assert!(!children_of(std::process::id()).contains(&pid));
    }
}
