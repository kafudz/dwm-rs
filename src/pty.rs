use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use winit::event_loop::EventLoopProxy;

use crate::config;

#[derive(Debug)]
pub enum UiEvent {
    PtyOutputReady,
    PtyExit(String),
}

#[derive(Default)]
struct OutputState {
    queue: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    wake_queued: bool,
    closed: bool,
}

type SharedOutput = Arc<(Mutex<OutputState>, Condvar)>;

const MAX_OUTPUT_CHUNK_BYTES: usize = 8 * 1024;

/// Coalesces short PTY reads to keep VecDeque node and allocation overhead
/// bounded as well as the total payload bytes.
fn enqueue_output_chunk(state: &mut OutputState, bytes: &[u8]) {
    let can_append = state.queue.back()
        .map(|chunk| chunk.len().saturating_add(bytes.len()) <= MAX_OUTPUT_CHUNK_BYTES)
        .unwrap_or(false);
    if can_append {
        if let Some(chunk) = state.queue.back_mut() {
            chunk.extend_from_slice(bytes);
        }
    } else {
        state.queue.push_back(bytes.to_vec());
    }
    state.queued_bytes = state.queued_bytes.saturating_add(bytes.len());
}

fn close_output(output: &SharedOutput) {
    let (lock, space_available) = &**output;
    let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    state.closed = true;
    space_available.notify_all();
}

/// Owns the PTY master and a bounded writer queue. The read and child-wait
/// operations run on dedicated threads, never on the window/event thread.
pub struct PtySession {
    master: Box<dyn MasterPty + Send>,
    input_tx: SyncSender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    output: SharedOutput,
}

impl PtySession {
    pub fn spawn(
        program: OsString,
        args: Vec<OsString>,
        cols: usize,
        rows: usize,
        proxy: EventLoopProxy<UiEvent>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: rows.clamp(2, config::MAX_ROWS) as u16,
            cols: cols.clamp(2, config::MAX_COLS) as u16,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut command = CommandBuilder::new(program);
        command.args(args);
        command.env("TERM", config::TERM);
        command.env("COLORTERM", "truecolor");

        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let mut child = pair.slave.spawn_command(command)?;
        let mut killer = child.clone_killer();
        drop(pair.slave);

        let output: SharedOutput = Arc::new((Mutex::new(OutputState::default()), Condvar::new()));
        let (input_tx, input_rx) = sync_channel::<Vec<u8>>(64);
        if let Err(error) = thread::Builder::new()
            .name("st-rust-pty-writer".to_owned())
            .spawn(move || {
                let mut writer = writer;
                while let Ok(bytes) = input_rx.recv() {
                    if writer.write_all(&bytes).is_err() { break; }
                }
            })
        {
            let _ = killer.kill();
            return Err(Box::new(error));
        }

        let read_proxy = proxy.clone();
        let reader_output = Arc::clone(&output);
        if let Err(error) = thread::Builder::new()
            .name("st-rust-pty-reader".to_owned())
            .spawn(move || {
                let mut buffer = [0_u8; MAX_OUTPUT_CHUNK_BYTES];
                loop {
                    let size = match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(size) => size,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };

                    let (lock, space_available) = &*reader_output;
                    let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    while !state.closed
                        && state.queued_bytes.saturating_add(size) > config::MAX_OUTPUT_QUEUE_BYTES
                    {
                        state = space_available.wait(state)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    if state.closed { break; }

                    enqueue_output_chunk(&mut state, &buffer[..size]);
                    if !state.wake_queued {
                        state.wake_queued = true;
                        if read_proxy.send_event(UiEvent::PtyOutputReady).is_err() {
                            state.closed = true;
                            space_available.notify_all();
                            break;
                        }
                    }
                }
            })
        {
            let _ = killer.kill();
            return Err(Box::new(error));
        }

        if let Err(error) = thread::Builder::new()
            .name("st-rust-child-wait".to_owned())
            .spawn(move || {
                let result = child.wait();
                let status = match result {
                    Ok(status) => format!("process exited: {status:?}"),
                    Err(error) => format!("process wait failed: {error}"),
                };
                let _ = proxy.send_event(UiEvent::PtyExit(status));
            })
        {
            close_output(&output);
            let _ = killer.kill();
            return Err(Box::new(error));
        }

        Ok(Self { master: pair.master, input_tx, killer, output })
    }

    pub fn take_output(&self) -> Vec<Vec<u8>> {
        let (lock, space_available) = &*self.output;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let chunks = state.queue.drain(..).collect();
        state.queued_bytes = 0;
        state.wake_queued = false;
        space_available.notify_all();
        chunks
    }

    pub fn write(&self, bytes: Vec<u8>) {
        for chunk in bytes.chunks(config::MAX_INPUT_CHUNK) {
            if self.input_tx.send(chunk.to_vec()).is_err() { break; }
        }
    }

    pub fn resize(&self, cols: usize, rows: usize, pixel_width: u32, pixel_height: u32) {
        let _ = self.master.resize(PtySize {
            rows: rows.clamp(2, config::MAX_ROWS) as u16,
            cols: cols.clamp(2, config::MAX_COLS) as u16,
            pixel_width: pixel_width.min(u16::MAX as u32) as u16,
            pixel_height: pixel_height.min(u16::MAX as u32) as u16,
        });
    }

    pub fn terminate(&mut self) {
        let _ = self.killer.kill();
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        close_output(&self.output);
        self.terminate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_queue_coalesces_small_reads_within_chunk_limit() {
        let mut state = OutputState::default();
        for _ in 0..(MAX_OUTPUT_CHUNK_BYTES * 2) {
            enqueue_output_chunk(&mut state, b"x");
        }
        assert_eq!(state.queued_bytes, MAX_OUTPUT_CHUNK_BYTES * 2);
        assert_eq!(state.queue.len(), 2);
        assert!(state.queue.iter().all(|chunk| chunk.len() <= MAX_OUTPUT_CHUNK_BYTES));
    }
}
