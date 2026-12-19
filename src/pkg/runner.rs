use regex::Regex;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
};
use tracing::info;
use which::which;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

use std::os::windows::process::CommandExt;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
};

use crate::pkg::config::{CommandSpec, RunConfig};
use crate::pkg::log_writer::{LogWriter, OutputStream};
use crate::pkg::logger::ExternalLogger;
use std::sync::Arc;

/// Owned Job Object handle. Closing it kills every process assigned to it
/// because the job is created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub struct Job(HANDLE);

// Safety: a kernel handle can be used and closed from any thread.
unsafe impl Send for Job {}

impl Drop for Job {
    fn drop(&mut self) {
        // Safety: the handle is owned by this struct and closed only once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn create_job_object() -> io::Result<Job> {
    // Safety: plain FFI call, the returned handle is checked before use.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::other(format!(
            "CreateJobObjectW failed: {}",
            io::Error::last_os_error()
        )));
    }
    let job = Job(handle);

    // Set the Job Object to kill all processes on close
    // Safety: JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a plain C struct, all zeroes is valid.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    // Safety: `info` outlives the call and the size matches the information class.
    let set_result = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if set_result == 0 {
        return Err(io::Error::other(format!(
            "Failed to set information on Job Object: {}",
            io::Error::last_os_error()
        )));
    }

    Ok(job)
}

fn assign_to_job(job: &Job, child: &Child) -> io::Result<()> {
    // Safety: both handles are valid for the duration of the call.
    let assign_result = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) };
    if assign_result == 0 {
        return Err(io::Error::other(format!(
            "Failed to assign process to Job Object: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// PID of the process started by `parent` from the program `exe` (a path or
/// a file name, with or without `.exe`), if it runs. `wsw status` finds the
/// external logger of a service this way: the service does not publish it.
pub fn child_process(parent: u32, exe: &str) -> io::Result<Option<u32>> {
    let file_name = |path: &str| {
        let name = path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(path)
            .to_lowercase();
        match name.strip_suffix(".exe") {
            Some(stem) => stem.to_string(),
            None => name,
        }
    };
    let wanted = file_name(exe);

    // Safety: plain FFI call, the handle is checked and closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Handle(snapshot);

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // Safety: `entry` is a properly sized PROCESSENTRY32W.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
    while more {
        if entry.th32ParentProcessID == parent {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            if file_name(&String::from_utf16_lossy(&entry.szExeFile[..len])) == wanted {
                return Ok(Some(entry.th32ProcessID));
            }
        }
        // Safety: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
    Ok(None)
}

/// Resumes the threads of a process created with CREATE_SUSPENDED.
/// `std::process::Child` does not expose the handle of the main thread, so
/// the threads are found with a Toolhelp snapshot.
fn resume_process(pid: u32) -> io::Result<()> {
    // Safety: plain FFI call, the handle is checked and closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Handle(snapshot);

    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut resumed = 0;
    // Safety: `entry` is a properly sized THREADENTRY32.
    let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            // Safety: the thread handle is checked and closed right away.
            unsafe {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    let thread = Handle(thread);
                    if ResumeThread(thread.0) != u32::MAX {
                        resumed += 1;
                    }
                }
            }
        }
        // Safety: as above.
        more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
    }
    if resumed == 0 {
        return Err(io::Error::other(format!(
            "cannot resume process {}: {}",
            pid,
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// Owned kernel handle, closed on drop.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // Safety: the handle is owned by this struct and closed only once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// A running child process together with the Job Object that owns its
/// whole process tree.
pub struct ChildProcess {
    pub child: Child,
    // Dropping the job kills the whole process tree
    job: Option<Job>,
}

impl ChildProcess {
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Kills the whole process tree and reaps the child.
    pub fn kill_tree(&mut self) {
        self.job.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        self.kill_tree();
    }
}

/// The executable of the command, used to pick the default working directory.
fn command_executable(command: &CommandSpec) -> Option<String> {
    match command {
        CommandSpec::Shell(cmdline) => extract_executable(cmdline),
        CommandSpec::Exec { exe, .. } => Some(exe.clone()),
    }
}

fn find_working_dir(command: &CommandSpec, working_dir: Option<String>) -> PathBuf {
    let mut cmd_working_dir: PathBuf = Path::new(".").to_path_buf();

    // Check if the working directory is provided and not empty
    if let Some(dir) = working_dir {
        cmd_working_dir = PathBuf::from(dir);
        if cmd_working_dir != Path::new("") {
            return cmd_working_dir;
        }
    }

    // Attempt to find the working directory from the executable
    if let Some(exe) = command_executable(command) {
        if let Some(parent) = Path::new(&exe).parent() {
            cmd_working_dir = Path::new(parent).to_path_buf();
        }

        if cmd_working_dir == Path::new("")
            && let Ok(path) = which(exe)
            && let Some(parent) = path.parent()
        {
            cmd_working_dir = Path::new(parent).to_path_buf();
        }
    }

    cmd_working_dir
}

/// Builds the process for a command: shell command lines go through
/// `cmd.exe /C`, executables are started directly (the standard library
/// quotes the arguments following the `CommandLineToArgvW` rules).
fn build_command(command: &CommandSpec) -> Command {
    match command {
        CommandSpec::Shell(cmdline) => {
            let mut process = Command::new("cmd.exe");
            process.arg("/C").arg(cmdline);
            process
        }
        CommandSpec::Exec { exe, args } => {
            let mut process = Command::new(exe);
            process.args(args);
            process
        }
    }
}

/// Where the output of a spawned process goes.
pub enum Output {
    /// Nowhere
    Discard,
    /// The log of wsw (the in-process logger)
    Log,
    /// The external logger (`--logger`)
    Logger(Arc<ExternalLogger>),
}

/// Working directory of the wrapped process, also used by the hooks and by
/// the external logger.
pub fn working_dir(config: &RunConfig) -> PathBuf {
    find_working_dir(&config.command, config.working_dir.clone())
}

pub fn run_command(
    config: &RunConfig,
    env: &[(String, String)],
    logger: Option<&Arc<ExternalLogger>>,
) -> io::Result<ChildProcess> {
    // detect the more appropriate working directory for the command line
    let cmd_working_dir = find_working_dir(&config.command, config.working_dir.clone());
    info!("Command: {}", config.command);
    info!("Working directory: {:?}", cmd_working_dir);

    let mut command = build_command(&config.command);
    command
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cmd_working_dir);
    let output = match logger {
        Some(logger) => Output::Logger(Arc::clone(logger)),
        None if config.logs.disabled => Output::Discard,
        None => Output::Log,
    };
    spawn_in_job(command, Stdio::null(), output, 0)
}

/// Runs an auxiliary shell command line (stop command, hooks) with the
/// working directory and environment of the wrapped process. Its output
/// goes where the output of the wrapped process goes: to the external
/// logger if there is one, to the log of wsw otherwise.
pub fn spawn_shell_command(
    cmdline: &str,
    config: &RunConfig,
    env: &[(String, String)],
    logger: Option<&Arc<ExternalLogger>>,
) -> io::Result<ChildProcess> {
    let shell = CommandSpec::Shell(cmdline.to_string());
    let cmd_working_dir = find_working_dir(&config.command, config.working_dir.clone());
    let mut command = build_command(&shell);
    command
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cmd_working_dir);
    let output = match logger {
        Some(logger) => Output::Logger(Arc::clone(logger)),
        None => Output::Log,
    };
    spawn_in_job(command, Stdio::null(), output, 0)
}

/// Spawns a process in a new Job Object, forwarding its output as asked.
pub fn spawn_in_job(
    mut command: Command,
    stdin: Stdio,
    output: Output,
    creation_flags: u32,
) -> io::Result<ChildProcess> {
    // Create a Job Object
    // The Job Object is used to manage the process and its children
    // and to ensure that all processes are terminated when the Job Object is closed
    // or when the process exits. Windows does not supports child processes
    // that are not part of the Job Object. It's not like Linux where you can fork a child process
    // and it will be a child of the parent process. In Windows, the child process is not a child of the parent process
    // unless the parent process is a Job Object. So we need to create a Job Object and assign the process to it.
    let job = create_job_object()?;

    // When logs are disabled nobody would drain the pipes and the child
    // would block as soon as they are full, so discard the output instead.
    let stdio = || match output {
        Output::Discard => Stdio::null(),
        Output::Log | Output::Logger(_) => Stdio::piped(),
    };

    // Started suspended and resumed only once in the Job: a process it
    // spawns right away could otherwise escape the Job, and survive the stop
    let mut child = command
        .creation_flags(creation_flags | CREATE_SUSPENDED)
        .stdin(stdin)
        .stdout(stdio())
        .stderr(stdio())
        .spawn()?;

    if let Err(e) = assign_to_job(&job, &child).and_then(|_| resume_process(child.id())) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }

    if let Some(mut stdout) = child.stdout.take() {
        let mut writer = output_writer(&output, OutputStream::Stdout);
        thread::spawn(move || {
            let _ = std::io::copy(&mut stdout, &mut writer);
        });
    }
    if let Some(mut stderr) = child.stderr.take() {
        let mut writer = output_writer(&output, OutputStream::Stderr);
        thread::spawn(move || {
            let _ = std::io::copy(&mut stderr, &mut writer);
        });
    }

    Ok(ChildProcess {
        child,
        job: Some(job),
    })
}

fn output_writer(output: &Output, stream: OutputStream) -> Box<dyn io::Write + Send> {
    match output {
        Output::Logger(logger) => Box::new(logger.writer()),
        _ => Box::new(LogWriter::new(stream)),
    }
}

fn extract_executable(command: &str) -> Option<String> {
    // Regex to capture quoted or unquoted executable paths at the beginning.
    // For unquoted paths, we look for patterns ending with .exe (common executable extension)
    // followed by a space and arguments, or end of string.
    let re = Regex::new(r#"^(?:"([^"]+)"|([^"]*\.exe))(?:\s|$)"#).ok()?;

    let caps = re.captures(command)?;
    // Choose the matching capture group: either quoted (1) or unquoted (2)
    caps.get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_executable_with_quoted_path() {
        let command = r#""C:\Program Files\SomeApp\app.exe" --arg1 --arg2"#;
        let result = extract_executable(command);
        assert_eq!(
            result,
            Some(String::from(r#"C:\Program Files\SomeApp\app.exe"#))
        );
    }

    #[test]
    fn test_extract_executable_with_unquoted_path() {
        let command = r#"C:\SomeApp\app.exe --arg1 --arg2"#;
        let result = extract_executable(command);
        assert_eq!(result, Some(String::from(r#"C:\SomeApp\app.exe"#)));
    }

    #[test]
    fn test_extract_executable_with_no_arguments() {
        let command = r#"C:\SomeApp\app.exe"#;
        let result = extract_executable(command);
        assert_eq!(result, Some(String::from(r#"C:\SomeApp\app.exe"#)));
    }

    #[test]
    fn test_executable_with_spaces() {
        let cmdline = r#"C:\Program Files\app.exe --arg1"#;
        let result = extract_executable(cmdline);
        assert_eq!(result, Some(String::from(r#"C:\Program Files\app.exe"#)));
    }

    #[test]
    fn test_extract_executable_with_empty_string() {
        let command = r#""#;
        let result = extract_executable(command);
        assert_eq!(result, None);
    }

    #[test]
    fn test_find_working_dir_with_provided_working_dir() {
        let cmdline = CommandSpec::Shell(r#"C:\SomeApp\app.exe --arg1"#.into());
        let working_dir = Some(String::from(r#"C:\CustomDir"#));
        let result = find_working_dir(&cmdline, working_dir);
        assert_eq!(result, PathBuf::from(r#"C:\CustomDir"#));
    }

    #[test]
    fn test_find_working_dir_with_executable_path() {
        let cmdline = CommandSpec::Shell(r#"C:\SomeApp\app.exe --arg1"#.into());
        let result = find_working_dir(&cmdline, None);
        assert_eq!(result, PathBuf::from(r#"C:\SomeApp"#));
    }

    #[test]
    fn test_find_working_dir_with_exe() {
        let command = CommandSpec::Exec {
            exe: r"C:\Redmine\ruby\bin\ruby.exe".into(),
            args: vec!["exec".into()],
        };
        let result = find_working_dir(&command, None);
        assert_eq!(result, PathBuf::from(r"C:\Redmine\ruby\bin"));
    }

    #[test]
    fn test_find_working_dir_with_empty_command() {
        let cmdline = CommandSpec::Shell(String::new());
        let result = find_working_dir(&cmdline, None);
        assert_eq!(result, PathBuf::from(r#"."#));
    }
}
