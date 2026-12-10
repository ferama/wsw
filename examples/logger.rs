//! Minimal external logger for `wsw install --logger`.
//!
//! wsw starts the logger and writes the output of the wrapped process to its
//! standard input, one line at a time. The logger decides what to do with it:
//! this one appends every line, with a timestamp of its own, to a file.
//! When the service stops the input is closed: write what is left and exit.
//!
//! ```text
//! cargo build --release --example logger
//! wsw install --name myapp --exe C:\MyApp\app.exe ^
//!     --logger "C:\MyApp\logger.exe C:\MyApp\logs\app.log"
//! ```

use std::fs::OpenOptions;
use std::io::{self, BufRead, Write};

fn main() -> io::Result<()> {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: logger <file>");
        std::process::exit(2);
    };
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;

    let mut input = io::stdin().lock();
    // Bytes, not text: the output is not necessarily valid UTF-8
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let now = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f");
        write!(file, "{now} ")?;
        file.write_all(&line)?;
    }
}
