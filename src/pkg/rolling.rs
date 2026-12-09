//! Log file writer rotating by time and, optionally, by size.
//!
//! By default the file names follow the scheme of `tracing-appender`:
//! `<name>.<period>` (or just `<name>` without time rotation), with a
//! `.<n>` suffix for the files created when the current one exceeds the
//! maximum size. A name with a `{date}` placeholder says where the period
//! goes instead, to keep a file extension: `app-{date}.log` gives
//! `app-2026-10-07.log` and `app-2026-10-07.1.log` (see [`LogName`]).
//! Only the `max_files` most recent files are kept.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};

use crate::pkg::config::LogRotation;

/// Placeholder of the rotation period in a log file name.
pub const DATE: &str = "{date}";

/// A log file name split around the rotation period. The files are named
/// `<head>[<sep><period>][.<n>]<tail>`: the period is left out without time
/// rotation, `<n>` is the size index.
#[derive(Clone, Debug, PartialEq)]
pub struct LogName {
    head: String,
    sep: Option<char>,
    tail: String,
}

impl LogName {
    /// `name` holds at most one `{date}`. Without it the period is appended
    /// after a dot, as `tracing-appender` does.
    pub fn parse(name: &str) -> Self {
        match name.split_once(DATE) {
            None => Self {
                head: name.to_string(),
                sep: Some('.'),
                tail: String::new(),
            },
            Some((head, tail)) => {
                // The separator goes away with the period
                let sep = head.chars().last().filter(|c| matches!(c, '.' | '-' | '_'));
                let head = &head[..head.len() - sep.map_or(0, char::len_utf8)];
                Self {
                    head: head.to_string(),
                    sep,
                    tail: tail.to_string(),
                }
            }
        }
    }

    /// Name of the files holding the stderr of the wrapped process:
    /// `.err` goes before the extension (`app.log` -> `app.err.log`).
    pub fn stderr(&self) -> Self {
        let insert = |part: &str| {
            part.rfind('.')
                .map(|dot| format!("{}.err{}", &part[..dot], &part[dot..]))
        };
        let mut name = self.clone();
        if let Some(tail) = insert(&self.tail) {
            name.tail = tail;
        } else {
            name.head = insert(&self.head).unwrap_or_else(|| format!("{}.err", self.head));
        }
        name
    }

    /// The name before the period: what `tracing-appender` calls the prefix.
    pub fn head(&self) -> &str {
        &self.head
    }

    /// The file name without the size index and the tail.
    fn stem(&self, period: Option<&str>) -> String {
        match (period, self.sep) {
            (Some(period), Some(sep)) => format!("{}{}{}", self.head, sep, period),
            (Some(period), None) => format!("{}{}", self.head, period),
            (None, _) => self.head.clone(),
        }
    }

    fn file_name(&self, stem: &str, index: u32) -> String {
        if index == 0 {
            format!("{}{}", stem, self.tail)
        } else {
            format!("{}.{}{}", stem, index, self.tail)
        }
    }

    /// Size index of `name` if it is a file of `stem`.
    fn parse_index(&self, stem: &str, name: &str) -> Option<u32> {
        let rest = name.strip_prefix(stem)?.strip_suffix(self.tail.as_str())?;
        if rest.is_empty() {
            return Some(0);
        }
        rest.strip_prefix('.')?.parse().ok()
    }

    /// Whether `name` is one of the log files with this name, whatever the
    /// period and the size index.
    pub fn matches(&self, name: &str) -> bool {
        let Some(rest) = name
            .strip_prefix(self.head.as_str())
            .and_then(|rest| rest.strip_suffix(self.tail.as_str()))
        else {
            return false;
        };
        if rest.is_empty() {
            return true;
        }
        let body = match self.sep {
            Some(sep) => rest.strip_prefix(sep).or_else(|| rest.strip_prefix('.')),
            None => Some(rest),
        };
        body.is_some_and(|body| {
            !body.is_empty()
                && body
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '-' || c == '.')
        })
    }

    /// Compares two file names so that `x.10` sorts after `x.9`.
    fn natural_cmp(&self, a: &str, b: &str) -> std::cmp::Ordering {
        let strip = |s: &'_ str| s.strip_suffix(self.tail.as_str()).unwrap_or(s).to_string();
        natural_cmp(&strip(a), &strip(b))
    }
}

pub struct RollingFile {
    dir: PathBuf,
    name: LogName,
    rotation: LogRotation,
    max_size: Option<u64>,
    max_files: usize,
    now: Box<dyn Fn() -> DateTime<Local> + Send>,
    /// Name of the current file without the size index
    base: String,
    index: u32,
    file: Option<File>,
    size: u64,
}

impl RollingFile {
    pub fn new(
        dir: &Path,
        name: &LogName,
        rotation: LogRotation,
        max_size: Option<u64>,
        max_files: usize,
    ) -> io::Result<Self> {
        Self::with_clock(
            dir,
            name,
            rotation,
            max_size,
            max_files,
            Box::new(Local::now),
        )
    }

    fn with_clock(
        dir: &Path,
        name: &LogName,
        rotation: LogRotation,
        max_size: Option<u64>,
        max_files: usize,
        now: Box<dyn Fn() -> DateTime<Local> + Send>,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let mut writer = Self {
            dir: dir.to_path_buf(),
            name: name.clone(),
            rotation,
            max_size: max_size.filter(|size| *size > 0),
            max_files: max_files.max(1),
            now,
            base: String::new(),
            index: 0,
            file: None,
            size: 0,
        };
        writer.base = writer.current_base();
        writer.index = writer.last_index();
        writer.open()?;
        Ok(writer)
    }

    fn current_base(&self) -> String {
        let format = match self.rotation {
            LogRotation::Minutely => "%Y-%m-%d-%H-%M",
            LogRotation::Hourly => "%Y-%m-%d-%H",
            LogRotation::Daily => "%Y-%m-%d",
            LogRotation::Never => return self.name.stem(None),
        };
        self.name
            .stem(Some(&(self.now)().format(format).to_string()))
    }

    fn file_name(&self) -> String {
        self.name.file_name(&self.base, self.index)
    }

    /// Highest size index already used for the current base, to append to
    /// it after a restart instead of starting over.
    fn last_index(&self) -> u32 {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter_map(|name| self.name.parse_index(&self.base, &name))
            .max()
            .unwrap_or(0)
    }

    fn open(&mut self) -> io::Result<()> {
        let path = self.dir.join(self.file_name());
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(file);
        // The file just opened may already be full
        if self.is_full(1) {
            self.index += 1;
            return self.open();
        }
        self.prune();
        Ok(())
    }

    fn is_full(&self, incoming: usize) -> bool {
        match self.max_size {
            Some(max) => self.size > 0 && self.size + incoming as u64 > max,
            None => false,
        }
    }

    /// Deletes the oldest log files, keeping `max_files`.
    fn prune(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, String, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !self.name.matches(&name) {
                    return None;
                }
                let modified = entry.metadata().ok()?.modified().ok()?;
                Some((modified, name, entry.path()))
            })
            .collect();
        // Newest first; the name breaks ties between files written in the same instant
        files.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| self.name.natural_cmp(&b.1, &a.1))
        });
        let current = self.file_name();
        for (_, name, path) in files.into_iter().skip(self.max_files) {
            if name != current {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Compares names so that `x.10` sorts after `x.9`.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let split = |s: &str| -> (String, u32) {
        match s.rsplit_once('.') {
            Some((head, tail)) if tail.chars().all(|c| c.is_ascii_digit()) => {
                (head.to_string(), tail.parse().unwrap_or(0))
            }
            _ => (s.to_string(), 0),
        }
    };
    split(a).cmp(&split(b))
}

impl Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let base = self.current_base();
        if base != self.base {
            self.base = base;
            self.index = self.last_index();
            self.open()?;
        } else if self.is_full(buf.len()) {
            self.index += 1;
            self.open()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file not open"))?;
        file.write_all(buf)?;
        self.size += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::{Arc, Mutex};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("wsw-rolling-{}-{}", name, std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort_by(|a, b| natural_cmp(a, b));
            names
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.0.join(name)).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn clock(time: Arc<Mutex<DateTime<Local>>>) -> Box<dyn Fn() -> DateTime<Local> + Send> {
        Box::new(move || *time.lock().unwrap())
    }

    fn at(day: u32, hour: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 10, day, hour, 0, 0).unwrap()
    }

    #[test]
    fn rotates_by_size() {
        let dir = TempDir::new("size");
        let mut log = RollingFile::new(
            &dir.0,
            &LogName::parse("app.log"),
            LogRotation::Never,
            Some(10),
            10,
        )
        .unwrap();
        for line in ["12345\n", "67890\n", "abcde\n", "fghij\n", "k\n"] {
            log.write_all(line.as_bytes()).unwrap();
        }
        assert_eq!(
            dir.files(),
            vec!["app.log", "app.log.1", "app.log.2", "app.log.3"]
        );
        assert_eq!(dir.read("app.log"), "12345\n");
        assert_eq!(dir.read("app.log.1"), "67890\n");
        assert_eq!(dir.read("app.log.3"), "fghij\nk\n");
    }

    #[test]
    fn a_single_oversized_write_is_not_split() {
        let dir = TempDir::new("oversized");
        let mut log = RollingFile::new(
            &dir.0,
            &LogName::parse("app.log"),
            LogRotation::Never,
            Some(4),
            10,
        )
        .unwrap();
        log.write_all(b"0123456789\n").unwrap();
        log.write_all(b"x\n").unwrap();
        assert_eq!(dir.read("app.log"), "0123456789\n");
        assert_eq!(dir.read("app.log.1"), "x\n");
    }

    #[test]
    fn rotates_by_time_and_size() {
        let dir = TempDir::new("time");
        let time = Arc::new(Mutex::new(at(7, 10)));
        let mut log = RollingFile::with_clock(
            &dir.0,
            &LogName::parse("app.log"),
            LogRotation::Daily,
            Some(10),
            10,
            clock(time.clone()),
        )
        .unwrap();
        log.write_all(b"day one 1\n").unwrap();
        log.write_all(b"day one 2\n").unwrap();
        *time.lock().unwrap() = at(8, 0);
        log.write_all(b"day two\n").unwrap();
        assert_eq!(
            dir.files(),
            vec![
                "app.log.2026-10-07",
                "app.log.2026-10-07.1",
                "app.log.2026-10-08"
            ]
        );
        assert_eq!(dir.read("app.log.2026-10-08"), "day two\n");
    }

    #[test]
    fn appends_to_the_last_file_after_a_restart() {
        let dir = TempDir::new("restart");
        {
            let mut log = RollingFile::new(
                &dir.0,
                &LogName::parse("app.log"),
                LogRotation::Never,
                Some(10),
                10,
            )
            .unwrap();
            log.write_all(b"aaaaaaaa\n").unwrap();
            log.write_all(b"bbb\n").unwrap();
        }
        let mut log = RollingFile::new(
            &dir.0,
            &LogName::parse("app.log"),
            LogRotation::Never,
            Some(10),
            10,
        )
        .unwrap();
        log.write_all(b"ccc\n").unwrap();
        assert_eq!(dir.files(), vec!["app.log", "app.log.1"]);
        assert_eq!(dir.read("app.log.1"), "bbb\nccc\n");
    }

    #[test]
    fn keeps_only_max_files() {
        let dir = TempDir::new("prune");
        fs::write(dir.0.join("other.log"), "not ours").unwrap();
        fs::write(dir.0.join("app.log.err"), "not ours either").unwrap();
        let mut log = RollingFile::new(
            &dir.0,
            &LogName::parse("app.log"),
            LogRotation::Never,
            Some(2),
            3,
        )
        .unwrap();
        for i in 0..6 {
            // Distinct modification times
            std::thread::sleep(std::time::Duration::from_millis(20));
            log.write_all(format!("{i}\n").as_bytes()).unwrap();
        }
        assert_eq!(
            dir.files(),
            vec![
                "app.log.3",
                "app.log.4",
                "app.log.5",
                "app.log.err",
                "other.log"
            ]
        );
        assert_eq!(dir.read("app.log.5"), "5\n");
    }

    #[test]
    fn file_name_helpers() {
        let name = LogName::parse("a.log");
        assert_eq!(name.parse_index("a.log", "a.log"), Some(0));
        assert_eq!(name.parse_index("a.log", "a.log.12"), Some(12));
        assert_eq!(name.parse_index("a.log", "a.log.x"), None);
        assert_eq!(name.parse_index("a.log", "a.log2"), None);
        assert!(name.matches("a.log"));
        assert!(name.matches("a.log.2026-10-07.1"));
        assert!(!name.matches("a.logs"));
        assert!(!name.matches("a.log.err"));
        assert!(!name.matches("a.log."));
        assert_eq!(name.stderr(), LogName::parse("a.err.log"));
    }

    #[test]
    fn name_with_a_date_placeholder() {
        let name = LogName::parse("wsw-{date}.log");
        assert_eq!(name.head(), "wsw");
        assert_eq!(
            name.file_name(&name.stem(Some("2026-10-07")), 0),
            "wsw-2026-10-07.log"
        );
        assert_eq!(
            name.file_name(&name.stem(Some("2026-10-07")), 2),
            "wsw-2026-10-07.2.log"
        );
        // Without time rotation the separator goes away with the period
        assert_eq!(name.file_name(&name.stem(None), 0), "wsw.log");
        assert_eq!(name.file_name(&name.stem(None), 1), "wsw.1.log");
        assert_eq!(
            name.parse_index("wsw-2026-10-07", "wsw-2026-10-07.log"),
            Some(0)
        );
        assert_eq!(
            name.parse_index("wsw-2026-10-07", "wsw-2026-10-07.3.log"),
            Some(3)
        );
        assert_eq!(
            name.parse_index("wsw-2026-10-07", "wsw-2026-10-08.log"),
            None
        );
        assert!(name.matches("wsw.log"));
        assert!(name.matches("wsw-2026-10-07.log"));
        assert!(name.matches("wsw-2026-10-07-13.1.log"));
        assert!(!name.matches("wsw-2026-10-07.err.log"));
        assert!(!name.matches("wsw-old.log"));
        assert!(!name.matches("wsw.logs"));
        assert!(!name.matches("log"));
        let err = name.stderr();
        assert_eq!(
            err.file_name(&err.stem(Some("2026-10-07")), 0),
            "wsw-2026-10-07.err.log"
        );
        assert!(err.matches("wsw-2026-10-07.err.log"));
        assert!(!err.matches("wsw-2026-10-07.log"));
    }

    #[test]
    fn rotates_with_a_date_placeholder() {
        let dir = TempDir::new("placeholder");
        let time = Arc::new(Mutex::new(at(7, 10)));
        let mut log = RollingFile::with_clock(
            &dir.0,
            &LogName::parse("wsw-{date}.log"),
            LogRotation::Daily,
            Some(10),
            2,
            clock(time.clone()),
        )
        .unwrap();
        log.write_all(b"day one 1\n").unwrap();
        log.write_all(b"day one 2\n").unwrap();
        assert_eq!(
            dir.files(),
            vec!["wsw-2026-10-07.1.log", "wsw-2026-10-07.log"]
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        *time.lock().unwrap() = at(8, 0);
        log.write_all(b"day two\n").unwrap();
        // Only the two most recent files are kept
        assert_eq!(
            dir.files(),
            vec!["wsw-2026-10-07.1.log", "wsw-2026-10-08.log"]
        );
        assert_eq!(dir.read("wsw-2026-10-08.log"), "day two\n");
    }
}
