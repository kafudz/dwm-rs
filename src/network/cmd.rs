//! Background command execution with timeouts: run a tool, capture
//! bounded output, and always reap the whole process group.

use super::*;

// Capture a small command's output without allowing a stalled desktop service
// (NetworkManager, PulseAudio, etc.) to block a popup indefinitely.
pub fn output_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<ProcessOutput> {
    command
        // Isolate the helper and any descendants so timeout cleanup never
        // signals the window manager or another desktop application.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = stop_child(&mut child);
        return Err(io::Error::other("command stdout pipe was not created"));
    };

    // Read the pipe on this thread. `poll` guarantees that a read is ready
    // before we call it, so a command that closes stdout early or leaves the
    // pipe inherited by a helper cannot strand a detached blocking reader.
    let deadline = Instant::now() + timeout;
    let mut output = Vec::with_capacity(4096);
    let mut child_status = None;
    let mut stdout_closed = false;
    let mut stdout_close_deadline = None;
    let mut buffer = [0_u8; 8192];

    loop {
        if child_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    child_status = Some(status);
                    stdout_close_deadline = Some(Instant::now() + COMMAND_OUTPUT_CLOSE_GRACE);
                }
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) => {
                    let _ = stop_child(&mut child);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("command exceeded {} ms", timeout.as_millis()),
                    ));
                }
                Err(error) => {
                    let _ = stop_child(&mut child);
                    return Err(error);
                }
            }
        }

        if stdout_closed {
            if child_status.is_some() {
                break;
            }
            // A command may close stdout and continue working. Avoid a tight
            // loop while still checking its exit status promptly.
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        if stdout_close_deadline.is_some_and(|close_deadline| Instant::now() >= close_deadline) {
            // The command exited, but a descendant still owns the pipe. Kill
            // the isolated process group before returning so it cannot leak.
            terminate_child_group(&child);
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "command stdout pipe stayed open after the command exited",
            ));
        }

        let ready = {
            let mut fds = [PollFd::new(&stdout, PollFlags::IN)];
            match poll(&mut fds, Some(&COMMAND_POLL_INTERVAL)) {
                Ok(0) => false,
                Ok(_) => true,
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => {
                    let _ = stop_child(&mut child);
                    return Err(error.into());
                }
            }
        };
        if !ready {
            continue;
        }

        match stdout.read(&mut buffer) {
            Ok(0) => stdout_closed = true,
            Ok(read) => {
                if output.len().saturating_add(read) > MAX_COMMAND_OUTPUT_BYTES {
                    let _ = stop_child(&mut child);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("command output exceeded {MAX_COMMAND_OUTPUT_BYTES} bytes"),
                    ));
                }
                output.extend_from_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => {
                let _ = stop_child(&mut child);
                return Err(error);
            }
        }
    }

    let status = child_status.ok_or_else(|| {
        io::Error::other("command stdout closed before the child exit status was observed")
    })?;
    Ok(ProcessOutput {
        status,
        stdout: output,
        stderr: Vec::new(),
    })
}

pub(super) fn status_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<ExitStatus> {
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let deadline = Instant::now() + timeout;
    let mut delay = Duration::from_millis(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                // Back off: quick commands are noticed within a few ms, slow
                // ones cost at most 20 wake-ups a second.
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = stop_child(&mut child);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("command exceeded {} ms", timeout.as_millis()),
                ));
            }
            Err(error) => {
                let _ = stop_child(&mut child);
                return Err(error);
            }
        }
    }
}

/// Kill the private process group created for a timed helper command.
///
/// All callers must set `Command::process_group(0)` before spawning. The
/// direct-child kill in `stop_child` remains as a fallback for commands that
/// deliberately leave their original process group.
pub(super) fn terminate_child_group(child: &Child) {
    let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
        return;
    };
    if let Err(error) = kill_process_group(group, Signal::KILL) {
        if error != rustix::io::Errno::SRCH {
            tracing::debug!(pid = child.id(), %error, "could not terminate helper process group");
        }
    }
}

pub(super) fn stop_child(child: &mut Child) -> io::Result<()> {
    terminate_child_group(child);
    match child.kill() {
        Ok(()) => {}
        // The process may already have exited (and been observed by
        // `try_wait`) while a descendant still remains in its process group.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
        Err(error) => {
            tracing::debug!(pid = child.id(), %error, "direct child kill fallback failed");
        }
    }
    child.wait().map(|_| ())
}

// Popup headings and other in-popup controls still use Nerd Font glyphs.
// The bar's network/volume/power status controls are rendered as text labels.
