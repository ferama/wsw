//! External logger (`--logger`): a process that receives the output of the
//! wrapped process on its standard input, like `multilog` in daemontools.
//!
//! By default the output of the wrapped process is written by wsw itself
//! (the in-process logger: the rotated `<name>.log` files). With an external
//! logger, file names, formats, rotation, forwarding and so on are up to
//! that program, and a bug in it cannot take the service down.
//!
//! wsw sits between the two processes instead of handing the pipe of the
//! logger to the wrapped process: the wrapped process never sees a broken
//! pipe, and the logger can be restarted when it exits, without restarting
//! the service. The bytes are forwarded as they are, one line at a time so
//! that stdout and stderr lines are never mixed.
//!
//! The output waits in a queue ([`QUEUE_BYTES`]) for a thread that writes it
//! to the logger, so a logger that is slow for a while (a busy disk, a
//! network transfer) does not slow the wrapped process down. Nothing is
//! thrown away while the logger runs: once the queue is full the wrapped
//! process waits when it writes its output, as it would with a pipe.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{error, info, warn};
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

use crate::pkg::cmdline;
use crate::pkg::log_writer::RawLineBuffer;
use crate::pkg::runner::{ChildProcess, Output, spawn_in_job};

/// Time given to the logger to write what it received and exit, once its
/// standard input is closed.
pub const LOGGER_STOP_TIMEOUT: Duration =
    Duration::from_secs(crate::pkg::config::LOGGER_STOP_TIMEOUT);
/// Minimum time between two starts of the logger.
const RESTART_DELAY: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Output of the wrapped process kept in memory while the logger is busy.
const QUEUE_BYTES: usize = 8 * 1024 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding a lock leaves nothing half done
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn count_lines(lines: &[u8]) -> u64 {
    lines.iter().filter(|&&b| b == b'\n').count().max(1) as u64
}

#[derive(Default)]
struct QueueState {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    /// Streams of the wrapped process still being forwarded
    writers: usize,
    closed: bool,
}

/// Queue of chunks of whole lines, limited in bytes. The lock is never held
/// while reading or writing a pipe.
struct Queue {
    max_bytes: usize,
    state: Mutex<QueueState>,
    changed: Condvar,
}

impl Queue {
    fn new(max_bytes: usize) -> Self {
        Queue {
            max_bytes,
            state: Mutex::new(QueueState::default()),
            changed: Condvar::new(),
        }
    }

    fn wait<'a>(&self, state: MutexGuard<'a, QueueState>) -> MutexGuard<'a, QueueState> {
        self.changed.wait(state).unwrap_or_else(|e| e.into_inner())
    }

    /// Adds a chunk, waiting while the queue is full. A chunk bigger than
    /// the whole queue is taken once the queue is empty. Gives the chunk
    /// back if the queue is closed.
    fn push(&self, chunk: Vec<u8>) -> Result<(), Vec<u8>> {
        let mut state = lock(&self.state);
        while !state.closed
            && !state.chunks.is_empty()
            && state.bytes + chunk.len() > self.max_bytes
        {
            state = self.wait(state);
        }
        if state.closed {
            return Err(chunk);
        }
        state.bytes += chunk.len();
        state.chunks.push_back(chunk);
        self.changed.notify_all();
        Ok(())
    }

    /// Takes the oldest chunk, waiting for one. Returns `None` once the
    /// queue is closed and empty.
    fn pop(&self) -> Option<Vec<u8>> {
        let mut state = lock(&self.state);
        loop {
            if let Some(chunk) = state.chunks.pop_front() {
                state.bytes -= chunk.len();
                self.changed.notify_all();
                return Some(chunk);
            }
            if state.closed {
                return None;
            }
            state = self.wait(state);
        }
    }

    fn add_writer(&self) {
        lock(&self.state).writers += 1;
    }

    fn remove_writer(&self) {
        lock(&self.state).writers -= 1;
        self.changed.notify_all();
    }

    /// Closes the queue once every writer is gone, or at the deadline.
    /// What is queued can still be taken; nothing more can be added.
    /// Returns false if a writer was left.
    fn close(&self, deadline: Instant) -> bool {
        let mut state = lock(&self.state);
        while state.writers > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state.closed = true;
        self.changed.notify_all();
        state.writers == 0
    }
}

#[derive(Default)]
struct Process {
    /// The logger. Dropping it kills its whole tree
    child: Option<ChildProcess>,
    /// Set when the service stops: the logger is not started any more
    stopped: bool,
}

/// What the thread writing to the logger shares with the rest of wsw.
struct Shared {
    cmdline: String,
    working_dir: std::path::PathBuf,
    env: Vec<(String, String)>,
    queue: Queue,
    process: Mutex<Process>,
    /// Lines that could not be given to the logger
    dropped: AtomicU64,
}

pub struct ExternalLogger {
    shared: Arc<Shared>,
    forwarder: Mutex<Option<JoinHandle<()>>>,
}

impl Shared {
    /// Starts the logger, unless the service is stopping.
    fn spawn(&self) -> io::Result<ChildStdin> {
        let argv = cmdline::split(&self.cmdline);
        let Some((exe, args)) = argv.split_first() else {
            return Err(io::Error::other("the logger command line is empty"));
        };
        let mut command = Command::new(exe);
        command
            .args(args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.working_dir);
        let mut process = lock(&self.process);
        if process.stopped {
            return Err(io::Error::other("the service is stopping"));
        }
        // Whatever the logger itself prints ends up in the log of wsw.
        // The logger must outlive the wrapped process to log its last lines:
        // in the foreground it must not get the Ctrl+C of the user
        let mut child = spawn_in_job(
            command,
            Stdio::piped(),
            Output::Log,
            CREATE_NEW_PROCESS_GROUP,
        )?;
        let stdin = child
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("the logger has no standard input"))?;
        info!("Logger started with PID {}: {}", child.id(), self.cmdline);
        process.child = Some(child);
        Ok(stdin)
    }

    /// Tells whether the logger is running, logging how it exited if not.
    fn is_running(&self) -> bool {
        let mut process = lock(&self.process);
        let Some(child) = &mut process.child else {
            return false;
        };
        match child.child.try_wait() {
            Ok(None) => return true,
            Ok(Some(status)) => error!("Logger exited with status: {}", status),
            Err(e) => error!("Failed to check the logger status: {}", e),
        }
        process.child = None;
        false
    }

    fn stopped(&self) -> bool {
        lock(&self.process).stopped
    }

    fn report_dropped(&self) {
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            warn!("{} lines could not be given to the logger", dropped);
        }
    }

    /// Writes the queue to the logger until the queue is closed and empty,
    /// then closes the input of the logger. Only this thread starts the
    /// logger again and writes to it. While the logger is not running the
    /// output is lost, and counted, so that a logger that cannot be started
    /// does not stop the wrapped process.
    fn forward(&self, stdin: ChildStdin) {
        let mut stdin = Some(stdin);
        let mut last_start = Instant::now();
        while let Some(lines) = self.queue.pop() {
            if stdin.is_some() && !self.is_running() {
                stdin = None;
            }
            if stdin.is_none() && last_start.elapsed() >= RESTART_DELAY && !self.stopped() {
                last_start = Instant::now();
                match self.spawn() {
                    Ok(new_stdin) => {
                        self.report_dropped();
                        stdin = Some(new_stdin);
                    }
                    Err(e) => error!("Failed to start the logger: {}", e),
                }
            }
            let written = match &mut stdin {
                Some(pipe) => match pipe.write_all(&lines) {
                    Ok(()) => true,
                    Err(e) => {
                        // The logger closed its input or died: found out,
                        // and restarted, with the next lines
                        error!("Failed to write to the logger: {}", e);
                        false
                    }
                },
                None => false,
            };
            if !written {
                stdin = None;
                self.dropped
                    .fetch_add(count_lines(&lines), Ordering::Relaxed);
            }
        }
    }
}

impl ExternalLogger {
    /// Starts the logger. `cmdline` is split like a Windows command line and
    /// started directly, with the working directory and the environment of
    /// the wrapped process.
    pub fn start(
        cmdline: &str,
        working_dir: std::path::PathBuf,
        env: &[(String, String)],
    ) -> io::Result<Arc<Self>> {
        let shared = Arc::new(Shared {
            cmdline: cmdline.to_string(),
            working_dir,
            env: env.to_vec(),
            queue: Queue::new(QUEUE_BYTES),
            process: Mutex::new(Process::default()),
            dropped: AtomicU64::new(0),
        });
        let stdin = shared.spawn()?;
        let forwarder = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || shared.forward(stdin))
        };
        Ok(Arc::new(ExternalLogger {
            shared,
            forwarder: Mutex::new(Some(forwarder)),
        }))
    }

    /// Queues a chunk of whole lines for the logger, waiting while the queue
    /// is full.
    fn write(&self, lines: Vec<u8>) {
        if let Err(lines) = self.shared.queue.push(lines) {
            self.shared
                .dropped
                .fetch_add(count_lines(&lines), Ordering::Relaxed);
        }
    }

    /// Returns a writer forwarding one output stream of the wrapped process.
    pub fn writer(self: &Arc<Self>) -> LoggerWriter {
        self.shared.queue.add_writer();
        LoggerWriter {
            logger: Arc::clone(self),
            lines: RawLineBuffer::new(),
        }
    }

    /// Closes the input of the logger, once everything the wrapped process
    /// wrote has been forwarded, and waits for the logger to exit. It is
    /// killed if it does not within [`LOGGER_STOP_TIMEOUT`].
    pub fn shutdown(&self) {
        let deadline = Instant::now() + LOGGER_STOP_TIMEOUT;
        let shared = &self.shared;
        if !shared.queue.close(deadline) {
            warn!("The output of the wrapped process is still open, closing the logger");
        }
        // The thread writes what is queued, then closes the input of the
        // logger: the logger writes what is left and exits
        let forwarder = lock(&self.forwarder).take();
        let forwarded = || forwarder.as_ref().is_none_or(|thread| thread.is_finished());
        while !forwarded() && Instant::now() < deadline {
            std::thread::sleep(POLL_INTERVAL);
        }
        let mut exited = false;
        while forwarded() && !exited && Instant::now() < deadline {
            let mut process = lock(&shared.process);
            match process.child.as_mut().map(|child| child.child.try_wait()) {
                Some(Ok(None)) => {}
                Some(Ok(Some(status))) => {
                    info!("Logger exited with status: {}", status);
                    exited = true;
                }
                Some(Err(e)) => {
                    error!("Failed to check the logger status: {}", e);
                    exited = true;
                }
                None => exited = true,
            }
            drop(process);
            if !exited {
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        if !exited {
            warn!(
                "Logger did not exit within {:?}, killing it",
                LOGGER_STOP_TIMEOUT
            );
        }
        // Dropping the process kills its whole tree. A thread still writing
        // to it gets an error and counts what is left in the queue as lost
        let child = {
            let mut process = lock(&shared.process);
            process.stopped = true;
            process.child.take()
        };
        drop(child);
        if let Some(thread) = forwarder {
            let _ = thread.join();
        }
        shared.report_dropped();
    }
}

/// Forwards one output stream of the wrapped process to the external logger.
pub struct LoggerWriter {
    logger: Arc<ExternalLogger>,
    lines: RawLineBuffer,
}

impl Write for LoggerWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(lines) = self.lines.push(buf) {
            self.logger.write(lines);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LoggerWriter {
    fn drop(&mut self) {
        // The stream ended: forward the last line even without a terminator
        if let Some(line) = self.lines.finish() {
            self.logger.write(line);
        }
        self.logger.shared.queue.remove_writer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn queue_keeps_order() {
        let queue = Queue::new(100);
        queue.push(b"a\n".to_vec()).unwrap();
        queue.push(b"b\n".to_vec()).unwrap();
        assert!(queue.close(far()));
        assert_eq!(queue.pop().as_deref(), Some(&b"a\n"[..]));
        assert_eq!(queue.pop().as_deref(), Some(&b"b\n"[..]));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn queue_full_waits_for_room() {
        let queue = Arc::new(Queue::new(4));
        queue.push(b"12\n".to_vec()).unwrap();
        let pushed = Arc::new(AtomicBool::new(false));
        let thread = {
            let (queue, pushed) = (Arc::clone(&queue), Arc::clone(&pushed));
            std::thread::spawn(move || {
                queue.push(b"34\n".to_vec()).unwrap();
                pushed.store(true, Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!pushed.load(Ordering::SeqCst));
        assert_eq!(queue.pop().as_deref(), Some(&b"12\n"[..]));
        thread.join().unwrap();
        assert!(pushed.load(Ordering::SeqCst));
        assert_eq!(queue.pop().as_deref(), Some(&b"34\n"[..]));
    }

    #[test]
    fn queue_takes_a_big_chunk_when_empty() {
        let queue = Queue::new(4);
        queue.push(b"0123456789\n".to_vec()).unwrap();
        assert_eq!(queue.pop().map(|chunk| chunk.len()), Some(11));
    }

    #[test]
    fn queue_close_releases_a_waiting_push() {
        let queue = Arc::new(Queue::new(4));
        queue.push(b"12\n".to_vec()).unwrap();
        let thread = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || queue.push(b"34\n".to_vec()))
        };
        std::thread::sleep(Duration::from_millis(100));
        queue.close(far());
        assert_eq!(thread.join().unwrap(), Err(b"34\n".to_vec()));
        // What was queued before is still there
        assert_eq!(queue.pop().as_deref(), Some(&b"12\n"[..]));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn queue_close_waits_for_the_writers() {
        let queue = Arc::new(Queue::new(4));
        queue.add_writer();
        assert!(!queue.close(Instant::now() + Duration::from_millis(50)));
        let queue = Arc::new(Queue::new(4));
        queue.add_writer();
        let thread = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || queue.close(far()))
        };
        std::thread::sleep(Duration::from_millis(100));
        queue.remove_writer();
        assert!(thread.join().unwrap());
    }
}
