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

use std::io::{self, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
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

struct Running {
    process: ChildProcess,
    stdin: ChildStdin,
}

struct State {
    running: Option<Running>,
    last_start: Instant,
    /// Lines lost while the logger was not running
    dropped: u64,
    /// Streams of the wrapped process still being forwarded
    writers: usize,
    stopped: bool,
}

pub struct ExternalLogger {
    cmdline: String,
    working_dir: std::path::PathBuf,
    env: Vec<(String, String)>,
    state: Mutex<State>,
    writers_done: Condvar,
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
        let logger = ExternalLogger {
            cmdline: cmdline.to_string(),
            working_dir,
            env: env.to_vec(),
            state: Mutex::new(State {
                running: None,
                last_start: Instant::now(),
                dropped: 0,
                writers: 0,
                stopped: false,
            }),
            writers_done: Condvar::new(),
        };
        let running = logger.spawn()?;
        logger.lock().running = Some(running);
        Ok(Arc::new(logger))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves nothing half done
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spawn(&self) -> io::Result<Running> {
        let argv = cmdline::split(&self.cmdline);
        let Some((exe, args)) = argv.split_first() else {
            return Err(io::Error::other("the logger command line is empty"));
        };
        let mut command = Command::new(exe);
        command
            .args(args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.working_dir);
        // Whatever the logger itself prints ends up in the log of wsw.
        // The logger must outlive the wrapped process to log its last lines:
        // in the foreground it must not get the Ctrl+C of the user
        let mut process = spawn_in_job(
            command,
            Stdio::piped(),
            Output::Log,
            CREATE_NEW_PROCESS_GROUP,
        )?;
        let stdin = process
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("the logger has no standard input"))?;
        info!("Logger started with PID {}: {}", process.id(), self.cmdline);
        Ok(Running { process, stdin })
    }

    /// Makes sure the logger is running, restarting it if it exited.
    fn ensure_running(&self, state: &mut State) -> bool {
        if let Some(running) = &mut state.running {
            match running.process.child.try_wait() {
                Ok(None) => return true,
                Ok(Some(status)) => error!("Logger exited with status: {}", status),
                Err(e) => error!("Failed to check the logger status: {}", e),
            }
            state.running = None;
        }
        if state.stopped || state.last_start.elapsed() < RESTART_DELAY {
            return false;
        }
        state.last_start = Instant::now();
        match self.spawn() {
            Ok(running) => {
                if state.dropped > 0 {
                    warn!(
                        "{} lines were lost while the logger was not running",
                        state.dropped
                    );
                    state.dropped = 0;
                }
                state.running = Some(running);
                true
            }
            Err(e) => {
                error!("Failed to start the logger: {}", e);
                false
            }
        }
    }

    /// Forwards a chunk of whole lines to the logger. The output is lost,
    /// and counted, while the logger is not running.
    fn write(&self, lines: &[u8]) {
        let mut state = self.lock();
        if self.ensure_running(&mut state)
            && let Some(running) = &mut state.running
        {
            match running.stdin.write_all(lines) {
                Ok(()) => return,
                // The logger closed its input or died: found out, and
                // restarted, by the next write
                Err(e) => error!("Failed to write to the logger: {}", e),
            }
        }
        state.dropped += lines.iter().filter(|&&b| b == b'\n').count().max(1) as u64;
    }

    /// Returns a writer forwarding one output stream of the wrapped process.
    pub fn writer(self: &Arc<Self>) -> LoggerWriter {
        self.lock().writers += 1;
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
        let mut state = self.lock();
        while state.writers > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                warn!("The output of the wrapped process is still open, closing the logger");
                break;
            }
            state = self
                .writers_done
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state.stopped = true;
        if state.dropped > 0 {
            warn!(
                "{} lines were lost while the logger was not running",
                state.dropped
            );
            state.dropped = 0;
        }
        let Some(Running { mut process, stdin }) = state.running.take() else {
            return;
        };
        drop(state);

        // End of input: the logger writes what is left and exits
        drop(stdin);
        loop {
            match process.child.try_wait() {
                Ok(Some(status)) => {
                    info!("Logger exited with status: {}", status);
                    return;
                }
                Ok(None) => {}
                Err(e) => {
                    error!("Failed to check the logger status: {}", e);
                    return;
                }
            }
            if Instant::now() >= deadline {
                warn!(
                    "Logger did not exit within {:?}, killing it",
                    LOGGER_STOP_TIMEOUT
                );
                // Dropping the process kills its whole tree
                return;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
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
            self.logger.write(&lines);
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
            self.logger.write(&line);
        }
        let mut state = self.logger.lock();
        state.writers -= 1;
        if state.writers == 0 {
            self.logger.writers_done.notify_all();
        }
    }
}
