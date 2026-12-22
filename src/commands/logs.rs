use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    path::PathBuf,
};

use crate::pkg::config::LogRotation;
use crate::pkg::logs::{self, SERVICE_LOG_PREFIX};
use crate::pkg::registry;

/// Prints a log line: with `full` as it is, otherwise only the output of the
/// wrapped process, without timestamps and wsw messages.
fn print_line(line: &str, full: bool, stderr: bool) {
    if full {
        println!("{}", line);
    } else if stderr {
        // Lines of the stderr file are `<timestamp> <line>`
        println!("{}", line.get(20..).unwrap_or(line));
    } else if let Some(message) = extract_message(line) {
        println!("{}", message);
    }
}

pub fn handle(name: &str, follow: bool, full: bool, stderr: bool) {
    // The log directory may be configured (--log-dir)
    let config = registry::read_config(name).ok().flatten();
    // The name of the files may be configured (--log-name)
    let configured_name = config
        .as_ref()
        .and_then(|config| config.log_name.clone())
        .filter(|log_name| !log_name.is_empty());
    // The files are recognized by the period of the rotation in their names
    let rotation = config
        .as_ref()
        .and_then(|config| config.log_rotation)
        .unwrap_or(LogRotation::Daily);
    // With an external logger the files of wsw only hold its own messages
    let external_logger = config
        .as_ref()
        .and_then(|config| config.logger.as_deref())
        .is_some_and(|logger| !logger.trim().is_empty());
    let full = if external_logger && !full && !stderr {
        eprintln!(
            "The output of the wrapped process goes to the external logger (--logger): \
             showing the messages of wsw only"
        );
        true
    } else {
        full
    };
    let configured_dir = config.and_then(|config| config.log_dir);
    let log_dir = logs::log_dir(configured_dir.as_deref());
    let log_name = if stderr {
        logs::err_log_name(name, configured_name.as_deref())
    } else {
        logs::log_name(name, configured_name.as_deref())
    };
    let res = fs::read_dir(log_dir.clone());
    match res {
        Ok(content) => {
            let mut log_files: Vec<PathBuf> = content
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file()
                        && path
                            .file_name()
                            .and_then(|f| f.to_str())
                            .map(|f| log_name.matches(f, rotation))
                            .unwrap_or(false)
                })
                .collect();

            if log_files.is_empty() {
                eprintln!("No log files found in {}", log_dir.display());
                std::process::exit(1);
            }
            log_files.sort_by_key(|path| {
                fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
            });
            let latest_log = log_files.pop().unwrap();
            let file = File::open(&latest_log)
                .unwrap_or_else(|_| panic!("Failed to open log file: {:?}", latest_log));

            if !follow {
                let reader = BufReader::new(file.try_clone().unwrap());
                for line_result in reader.lines() {
                    if let Ok(line) = line_result {
                        print_line(&line, full, stderr);
                    } else {
                        eprintln!("Failed to read line from log file: {:?}", latest_log);
                    }
                }
            } else {
                loop {
                    let reader = BufReader::new(file.try_clone().unwrap());
                    let mut lines = reader.lines().peekable();
                    while lines.peek().is_some() {
                        if let Some(Ok(line)) = lines.next() {
                            print_line(&line, full, stderr);
                        } else {
                            eprintln!("Failed to read line from log file: {:?}", latest_log);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
        }
        Err(e) => {
            eprintln!("Failed to read log directory: {}", e);
            std::process::exit(1);
        }
    }
}

/// Extracts the log message from a log line formatted as:
/// `2025-04-27 00:59:24  LEVEL  MESSAGE`
fn extract_message(line: &str) -> Option<&str> {
    // Skip timestamp (first 19 characters) + 2 spaces
    if line.len() < 21 {
        return None;
    }
    let after_timestamp = &line[21..];

    // Find the next space after LEVEL
    if let Some(space_idx) = after_timestamp.find(' ') {
        let message_start = 21 + space_idx + 1;
        if message_start < line.len() {
            let message = &line[message_start..];
            if message.trim_start().starts_with(SERVICE_LOG_PREFIX) {
                Some(message.trim_start()[SERVICE_LOG_PREFIX.len()..].trim())
            } else {
                // If the message doesn't start with the service log prefix, return None
                None
            }
        } else {
            None
        }
    } else {
        None
    }
}
