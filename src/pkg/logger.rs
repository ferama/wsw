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
//!
//! While the logger is not running (it exited and is being restarted, or it
//! cannot be started) the output is kept in the queue as well, but the
//! wrapped process never waits for a logger that is not there: once the
//! queue is full the oldest lines are dropped, and counted.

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
use crate::pkg::runtime::Published;

/// Time given to the logger to take what is still queued when the service
/// stops, before its standard input is closed.
pub const LOGGER_DRAIN_TIMEOUT: Duration =
    Duration::from_secs(crate::pkg::config::LOGGER_DRAIN_TIMEOUT);
/// Time given to the logger to write what it received and exit, once its
/// standard input is closed.
pub const LOGGER_STOP_TIMEOUT: Duration =
    Duration::from_secs(crate::pkg::config::LOGGER_STOP_TIMEOUT);
/// Minimum time between two starts of the logger.
const RESTART_DELAY: Duration = Duration::from_secs(1);
/// How often the logger is checked while there is no output to give it.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// When the service stops, time given to an output stream that is still
/// open with nothing left to forward (a process outside of the job holds it).
const WRITERS_GRACE: Duration = Duration::from_secs(1);
/// A logger that cannot be started is reported once, then once in this many
/// attempts.
const FAILURES_PER_REPORT: u32 = 60;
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
    /// The logger is not running: a full queue drops its oldest chunks
    /// instead of making the writers wait
    down: bool,
    /// The service stops: the queue is finished once it is empty and the
    /// writers are gone
    draining: bool,
    /// Nothing more is added nor taken
    closed: bool,
}

/// What [`Queue::pop`] found.
#[derive(Debug, PartialEq)]
enum Popped {
    Chunk(Vec<u8>),
    /// Nothing came within the time given
    Idle,
    /// Nothing will come any more
    Finished,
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

    fn wait_until<'a>(
        &self,
        state: MutexGuard<'a, QueueState>,
        deadline: Instant,
    ) -> Option<MutexGuard<'a, QueueState>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        Some(
            self.changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0,
        )
    }

    /// Adds a chunk. While the queue is full, waits for room if the logger
    /// runs, and drops the oldest chunks if it does not: returns the number
    /// of lines dropped. A chunk bigger than the whole queue is taken once
    /// the queue is empty. Gives the chunk back if the queue is closed.
    fn push(&self, chunk: Vec<u8>) -> Result<u64, Vec<u8>> {
        let mut state = lock(&self.state);
        let mut dropped = 0;
        loop {
            if state.closed {
                return Err(chunk);
            }
            if state.chunks.is_empty() || state.bytes + chunk.len() <= self.max_bytes {
                break;
            }
            if state.down {
                if let Some(oldest) = state.chunks.pop_front() {
                    state.bytes -= oldest.len();
                    dropped += count_lines(&oldest);
                }
            } else {
                state = self.wait(state);
            }
        }
        state.bytes += chunk.len();
        state.chunks.push_back(chunk);
        self.changed.notify_all();
        Ok(dropped)
    }

    /// Takes the oldest chunk, waiting for one at most `timeout`.
    fn pop(&self, timeout: Duration) -> Popped {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return Popped::Finished;
            }
            if let Some(chunk) = state.chunks.pop_front() {
                state.bytes -= chunk.len();
                self.changed.notify_all();
                return Popped::Chunk(chunk);
            }
            if state.draining && state.writers == 0 {
                return Popped::Finished;
            }
            match self.wait_until(state, deadline) {
                Some(guard) => state = guard,
                None => return Popped::Idle,
            }
        }
    }

    /// Tells the queue whether the logger runs (see [`Queue::push`]).
    fn set_down(&self, down: bool) {
        lock(&self.state).down = down;
        self.changed.notify_all();
    }

    /// Waits at most `timeout` while the logger is down, leaving the chunks
    /// in the queue. Returns true once nothing is left to wait for: the
    /// queue is closed, or it is draining, empty and without writers.
    fn wait_down(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.state);
        loop {
            let finished =
                state.closed || (state.draining && state.writers == 0 && state.chunks.is_empty());
            if finished {
                return true;
            }
            match self.wait_until(state, deadline) {
                Some(guard) => state = guard,
                None => return false,
            }
        }
    }

    fn add_writer(&self) {
        lock(&self.state).writers += 1;
    }

    fn remove_writer(&self) {
        lock(&self.state).writers -= 1;
        self.changed.notify_all();
    }

    /// The service stops: what is queued, and what the writers still add,
    /// is taken until the writers are gone.
    fn drain(&self) {
        lock(&self.state).draining = true;
        self.changed.notify_all();
    }

    /// Whether a writer is left with nothing queued.
    fn idle_writers(&self) -> bool {
        let state = lock(&self.state);
        state.writers > 0 && state.chunks.is_empty()
    }

    /// Closes the queue: nothing more is added nor taken.
    fn close(&self) {
        lock(&self.state).closed = true;
        self.changed.notify_all();
    }

    /// Empties the queue, returning the number of lines it held.
    fn take_all(&self) -> u64 {
        let mut state = lock(&self.state);
        state.bytes = 0;
        state
            .chunks
            .drain(..)
            .map(|chunk| count_lines(&chunk))
            .sum()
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
    /// Where the PID of the logger is published for `wsw status`
    published: Option<Published>,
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
        self.publish(Some(child.id()));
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
        self.publish(None);
        false
    }

    fn publish(&self, pid: Option<u32>) {
        if let Some(published) = &self.published {
            published.set_logger_pid(pid);
        }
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

    /// Writes the queue to the logger until the queue is finished, then
    /// closes the input of the logger. Only this thread starts the logger
    /// again and writes to it.
    ///
    /// The logger is watched even when there is no output: when it exits it
    /// is restarted, at most once every [`RESTART_DELAY`]. Meanwhile, and
    /// while it cannot be started, the output stays in the queue (see
    /// [`Queue::push`]): a logger that is not running never stops the
    /// wrapped process.
    fn forward(&self, stdin: Option<ChildStdin>) {
        let mut stdin = stdin;
        let mut last_start = Instant::now();
        // The first failure was reported by the caller
        let mut failures: u32 = if stdin.is_some() { 0 } else { 1 };
        self.queue.set_down(stdin.is_none());
        loop {
            if stdin.is_some() && !self.is_running() {
                stdin = None;
                self.queue.set_down(true);
            }
            if stdin.is_none() {
                let wait = RESTART_DELAY.saturating_sub(last_start.elapsed());
                if !wait.is_zero() {
                    if self.queue.wait_down(wait) {
                        break;
                    }
                    continue;
                }
                if self.stopped() || self.queue.wait_down(Duration::ZERO) {
                    break;
                }
                last_start = Instant::now();
                match self.spawn() {
                    Ok(new_stdin) => {
                        failures = 0;
                        self.report_dropped();
                        stdin = Some(new_stdin);
                        self.queue.set_down(false);
                    }
                    Err(e) => {
                        failures += 1;
                        if failures % FAILURES_PER_REPORT == 1 {
                            error!("Failed to start the logger ({} attempts): {}", failures, e);
                        }
                    }
                }
                continue;
            }
            match self.queue.pop(WATCH_INTERVAL) {
                Popped::Chunk(lines) => {
                    let pipe = stdin.as_mut().expect("the logger runs");
                    if let Err(e) = pipe.write_all(&lines) {
                        // The logger closed its input or died
                        error!("Failed to write to the logger: {}", e);
                        stdin = None;
                        self.queue.set_down(true);
                        self.dropped
                            .fetch_add(count_lines(&lines), Ordering::Relaxed);
                    }
                }
                Popped::Idle => {}
                Popped::Finished => break,
            }
        }
        // Whatever is left could not be given to the logger
        self.dropped
            .fetch_add(self.queue.take_all(), Ordering::Relaxed);
    }
}

impl ExternalLogger {
    /// Starts the logger. `cmdline` is split like a Windows command line and
    /// started directly, with the working directory and the environment of
    /// the wrapped process.
    ///
    /// A logger that cannot be started does not prevent the service from
    /// starting: it is tried again every [`RESTART_DELAY`], like a logger
    /// that exited, and the output waits in the queue meanwhile (its exe may
    /// be on a drive that is not there yet when the machine boots).
    ///
    /// `published` is where the PID of the logger is kept up to date for
    /// `wsw status`.
    pub fn start(
        cmdline: &str,
        working_dir: std::path::PathBuf,
        env: &[(String, String)],
        published: Option<Published>,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            cmdline: cmdline.to_string(),
            working_dir,
            env: env.to_vec(),
            queue: Queue::new(QUEUE_BYTES),
            process: Mutex::new(Process::default()),
            dropped: AtomicU64::new(0),
            published,
        });
        let stdin = match shared.spawn() {
            Ok(stdin) => Some(stdin),
            Err(e) => {
                error!(
                    "Failed to start the logger '{}': {}. Trying again every second; \
                     the output is kept meanwhile, up to {} MiB",
                    cmdline,
                    e,
                    QUEUE_BYTES / (1024 * 1024)
                );
                None
            }
        };
        let forwarder = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || shared.forward(stdin))
        };
        Arc::new(ExternalLogger {
            shared,
            forwarder: Mutex::new(Some(forwarder)),
        })
    }

    /// Queues a chunk of whole lines for the logger, waiting while the queue
    /// is full and the logger runs.
    fn write(&self, lines: Vec<u8>) {
        let dropped = match self.shared.queue.push(lines) {
            Ok(dropped) => dropped,
            Err(lines) => count_lines(&lines),
        };
        if dropped > 0 {
            self.shared.dropped.fetch_add(dropped, Ordering::Relaxed);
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

    /// Stops the logger when the service stops, in two steps with a time
    /// limit each:
    ///
    /// 1. what is queued is given to the logger ([`LOGGER_DRAIN_TIMEOUT`]),
    ///    then its input is closed;
    /// 2. the logger writes what it received and exits
    ///    ([`LOGGER_STOP_TIMEOUT`], counted from the moment its input is
    ///    closed). It is killed if it does not.
    ///
    /// A logger that does not take the queue in time is killed without the
    /// second step: it is not reading.
    pub fn shutdown(&self) {
        let shared = &self.shared;
        let forwarder = lock(&self.forwarder).take();
        let forwarded = || forwarder.as_ref().is_none_or(|thread| thread.is_finished());

        // The wrapped process is gone: its streams end as soon as what they
        // still hold is queued. A stream left open with nothing to forward
        // is not waited for long
        shared.queue.drain();
        let drain_deadline = Instant::now() + LOGGER_DRAIN_TIMEOUT;
        let mut idle_since: Option<Instant> = None;
        while !forwarded() {
            let now = Instant::now();
            if now >= drain_deadline {
                warn!(
                    "The logger did not take the output within {:?}",
                    LOGGER_DRAIN_TIMEOUT
                );
                break;
            }
            if !shared.queue.idle_writers() {
                idle_since = None;
            } else if now.duration_since(*idle_since.get_or_insert(now)) >= WRITERS_GRACE {
                warn!("The output of the wrapped process is still open, closing the logger");
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        // The thread stops taking chunks and closes the input of the logger,
        // unless it is blocked writing to a logger that does not read
        shared.queue.close();
        let closing = Instant::now() + POLL_INTERVAL * 10;
        while !forwarded() && Instant::now() < closing {
            std::thread::sleep(POLL_INTERVAL);
        }

        let mut exited = false;
        if forwarded() {
            let deadline = Instant::now() + LOGGER_STOP_TIMEOUT;
            loop {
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
                if exited || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            if !exited {
                warn!(
                    "Logger did not exit within {:?}, killing it",
                    LOGGER_STOP_TIMEOUT
                );
            }
        } else {
            warn!("Logger is not reading its input, killing it");
        }
        // Dropping the process kills its whole tree. A thread still writing
        // to it gets an error and counts what is left in the queue as lost
        let child = {
            let mut process = lock(&shared.process);
            process.stopped = true;
            process.child.take()
        };
        drop(child);
        shared.publish(None);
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

    const SOON: Duration = Duration::from_millis(50);
    const LATER: Duration = Duration::from_secs(60);

    fn chunk(text: &str) -> Popped {
        Popped::Chunk(text.as_bytes().to_vec())
    }

    #[test]
    fn queue_keeps_order() {
        let queue = Queue::new(100);
        assert_eq!(queue.push(b"a\n".to_vec()), Ok(0));
        assert_eq!(queue.push(b"b\n".to_vec()), Ok(0));
        queue.drain();
        assert_eq!(queue.pop(LATER), chunk("a\n"));
        assert_eq!(queue.pop(LATER), chunk("b\n"));
        assert_eq!(queue.pop(LATER), Popped::Finished);
    }

    #[test]
    fn queue_pop_gives_up_after_the_timeout() {
        let queue = Queue::new(100);
        assert_eq!(queue.pop(SOON), Popped::Idle);
    }

    #[test]
    fn queue_full_waits_for_room_while_the_logger_runs() {
        let queue = Arc::new(Queue::new(4));
        queue.push(b"12\n".to_vec()).unwrap();
        let pushed = Arc::new(AtomicBool::new(false));
        let thread = {
            let (queue, pushed) = (Arc::clone(&queue), Arc::clone(&pushed));
            std::thread::spawn(move || {
                assert_eq!(queue.push(b"34\n".to_vec()), Ok(0));
                pushed.store(true, Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!pushed.load(Ordering::SeqCst));
        assert_eq!(queue.pop(LATER), chunk("12\n"));
        thread.join().unwrap();
        assert!(pushed.load(Ordering::SeqCst));
        assert_eq!(queue.pop(LATER), chunk("34\n"));
    }

    #[test]
    fn queue_full_drops_the_oldest_while_the_logger_is_down() {
        let queue = Queue::new(8);
        queue.set_down(true);
        // Kept while there is room
        assert_eq!(queue.push(b"1\n2\n".to_vec()), Ok(0));
        assert_eq!(queue.push(b"3\n".to_vec()), Ok(0));
        // Then the oldest chunk (two lines) makes room, without waiting
        assert_eq!(queue.push(b"4\n5\n".to_vec()), Ok(2));
        assert_eq!(queue.pop(LATER), chunk("3\n"));
        assert_eq!(queue.pop(LATER), chunk("4\n5\n"));
    }

    #[test]
    fn queue_releases_a_waiting_push_when_the_logger_goes_down() {
        let queue = Arc::new(Queue::new(4));
        queue.push(b"12\n".to_vec()).unwrap();
        let thread = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || queue.push(b"34\n".to_vec()))
        };
        std::thread::sleep(Duration::from_millis(100));
        queue.set_down(true);
        assert_eq!(thread.join().unwrap(), Ok(1));
        assert_eq!(queue.pop(LATER), chunk("34\n"));
    }

    #[test]
    fn queue_takes_a_big_chunk_when_empty() {
        let queue = Queue::new(4);
        queue.push(b"0123456789\n".to_vec()).unwrap();
        assert_eq!(queue.pop(LATER), chunk("0123456789\n"));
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
        queue.close();
        assert_eq!(thread.join().unwrap(), Err(b"34\n".to_vec()));
        // Nothing is taken any more: what was queued is counted as lost
        assert_eq!(queue.pop(LATER), Popped::Finished);
        assert_eq!(queue.take_all(), 1);
        assert_eq!(queue.take_all(), 0);
    }

    #[test]
    fn queue_drains_until_the_writers_are_gone() {
        let queue = Arc::new(Queue::new(4));
        queue.add_writer();
        queue.push(b"12\n".to_vec()).unwrap();
        queue.drain();
        assert!(!queue.idle_writers());
        assert_eq!(queue.pop(LATER), chunk("12\n"));
        // A writer is left: it may still add something
        assert!(queue.idle_writers());
        assert_eq!(queue.pop(SOON), Popped::Idle);
        // A writer that waited for room gets it while draining
        queue.push(b"34\n".to_vec()).unwrap();
        let thread = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || {
                let pushed = queue.push(b"56\n".to_vec());
                queue.remove_writer();
                pushed
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(queue.pop(LATER), chunk("34\n"));
        assert_eq!(thread.join().unwrap(), Ok(0));
        assert_eq!(queue.pop(LATER), chunk("56\n"));
        assert_eq!(queue.pop(LATER), Popped::Finished);
    }

    #[test]
    fn queue_wait_down_keeps_the_chunks() {
        let queue = Queue::new(100);
        queue.set_down(true);
        queue.push(b"12\n".to_vec()).unwrap();
        assert!(!queue.wait_down(SOON));
        // Draining with something queued: the logger may still come back
        queue.drain();
        assert!(!queue.wait_down(SOON));
        assert_eq!(queue.pop(LATER), chunk("12\n"));
        assert!(queue.wait_down(LATER));
        let queue = Queue::new(100);
        queue.push(b"12\n".to_vec()).unwrap();
        queue.close();
        assert!(queue.wait_down(LATER));
    }
}
