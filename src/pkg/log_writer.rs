use chrono::Local;
use encoding_rs::WINDOWS_1252;
use std::io::{self, Write};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;

use crate::pkg::logs::{SERVICE_LOG_PREFIX, write_stderr_line};

pub struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", Local::now().format("%Y-%m-%d %H:%M:%S"))
    }
}

/// Lines longer than this are split, so that a child that never writes a
/// newline cannot make wsw buffer an unbounded amount of memory.
const MAX_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamEncoding {
    /// Not enough data seen yet to tell
    Unknown,
    /// UTF-8, or a legacy single byte code page as a fallback
    Bytes,
    /// UTF-16LE, as written by some Windows tools
    Utf16Le,
}

/// What the beginning of a stream says about its encoding, and the length of
/// its byte order mark. `None` while it could still be the beginning of a
/// BOM, or too short to tell.
fn detect_encoding(b: &[u8]) -> Option<(StreamEncoding, usize)> {
    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
    const UTF16_BOM: &[u8] = &[0xFF, 0xFE];
    if b.len() < UTF8_BOM.len() && (UTF8_BOM.starts_with(b) || UTF16_BOM.starts_with(b)) {
        // Could still be the beginning of a BOM: wait for more data
        None
    } else if b.starts_with(UTF16_BOM) {
        Some((StreamEncoding::Utf16Le, UTF16_BOM.len()))
    } else if b.starts_with(UTF8_BOM) {
        Some((StreamEncoding::Bytes, UTF8_BOM.len()))
    } else if b.len() >= 4 && b[0] != 0 && b[1] == 0 && b[3] == 0 {
        // ASCII text encoded as UTF-16LE: every other byte is zero
        Some((StreamEncoding::Utf16Le, 0))
    } else if (b.len() >= 2 && b[1] != 0) || b.len() >= 4 {
        Some((StreamEncoding::Bytes, 0))
    } else {
        None
    }
}

/// Index just past the first line terminator of `buf`, if it holds a whole
/// line. UTF-16 is searched by whole code units: the byte `0x0A` is also
/// half of other characters (U+010A), and the terminator is two bytes.
fn first_line_end(buf: &[u8], encoding: StreamEncoding) -> Option<usize> {
    match encoding {
        StreamEncoding::Utf16Le => buf
            .as_chunks::<2>()
            .0
            .iter()
            .position(|unit| *unit == [b'\n', 0])
            .map(|i| i * 2 + 2),
        _ => buf.iter().position(|&b| b == b'\n').map(|i| i + 1),
    }
}

/// Index just past the last line terminator of `buf`.
fn last_line_end(buf: &[u8], encoding: StreamEncoding) -> Option<usize> {
    match encoding {
        StreamEncoding::Utf16Le => buf
            .as_chunks::<2>()
            .0
            .iter()
            .rposition(|unit| *unit == [b'\n', 0])
            .map(|i| i * 2 + 2),
        _ => buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1),
    }
}

/// Largest split point of `buf` not greater than `max` that does not cut a
/// character in half.
fn safe_cut(buf: &[u8], encoding: StreamEncoding, max: usize) -> usize {
    match encoding {
        StreamEncoding::Utf16Le => {
            let mut cut = max - max % 2;
            let high_surrogate = |i: usize| (0xD8..=0xDB).contains(&buf[i + 1]);
            if cut >= 2 && high_surrogate(cut - 2) {
                cut -= 2;
            }
            cut
        }
        _ => match std::str::from_utf8(&buf[..max]) {
            // Only an incomplete trailing sequence moves the cut back
            Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => e.valid_up_to(),
            _ => max,
        },
    }
}

/// Splits a byte stream into lines, buffering incomplete lines across
/// writes. Lines are decoded only once complete, so multi-byte characters
/// split between two reads are never mangled: a `\n` byte cannot appear
/// inside a multi-byte UTF-8 sequence, and UTF-16 is split on whole code
/// units.
pub struct LineBuffer {
    buf: Vec<u8>,
    encoding: StreamEncoding,
}

impl Default for LineBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LineBuffer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            encoding: StreamEncoding::Unknown,
        }
    }

    /// Feeds a chunk of the stream, returning the lines it completed.
    pub fn push(&mut self, data: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(data);
        if self.encoding == StreamEncoding::Unknown {
            self.detect_encoding();
            if self.encoding == StreamEncoding::Unknown {
                return Vec::new();
            }
        }

        let mut lines = Vec::new();
        while let Some(end) = self.next_line_end() {
            let raw: Vec<u8> = self.buf.drain(..end).collect();
            self.emit(&raw, &mut lines);
        }
        while self.buf.len() > MAX_LINE_BYTES {
            let cut = self.safe_cut(MAX_LINE_BYTES);
            let raw: Vec<u8> = self.buf.drain(..cut).collect();
            self.emit(&raw, &mut lines);
        }
        lines
    }

    /// Returns the last, unterminated line, if any.
    pub fn finish(&mut self) -> Option<String> {
        if self.encoding == StreamEncoding::Unknown {
            self.encoding = StreamEncoding::Bytes;
        }
        let raw = std::mem::take(&mut self.buf);
        let mut lines = Vec::new();
        self.emit(&raw, &mut lines);
        lines.pop()
    }

    fn detect_encoding(&mut self) {
        if let Some((encoding, bom)) = detect_encoding(&self.buf) {
            // The lines are decoded: the BOM is not part of the text
            self.buf.drain(..bom);
            self.encoding = encoding;
        }
    }

    /// Index just past the next line terminator, if a full line is buffered.
    fn next_line_end(&self) -> Option<usize> {
        first_line_end(&self.buf, self.encoding)
    }

    /// Largest split point not greater than `max` that does not cut a
    /// character in half.
    fn safe_cut(&self, max: usize) -> usize {
        safe_cut(&self.buf, self.encoding, max)
    }

    fn emit(&self, raw: &[u8], lines: &mut Vec<String>) {
        let text = match self.encoding {
            StreamEncoding::Utf16Le => {
                let units: Vec<u16> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect();
                String::from_utf16_lossy(&units)
            }
            _ => match std::str::from_utf8(raw) {
                Ok(s) => s.to_string(),
                // Not UTF-8: assume the legacy ANSI code page
                Err(_) => WINDOWS_1252.decode(raw).0.into_owned(),
            },
        };
        let line = text.trim_end_matches(['\n', '\r']);
        if !line.is_empty() {
            lines.push(line.to_string());
        }
    }
}

/// Groups a byte stream in whole lines without decoding it, for the external
/// logger (`--logger`): two streams forwarded to the same pipe are then
/// mixed line by line, never in the middle of a line.
pub struct RawLineBuffer {
    buf: Vec<u8>,
    encoding: StreamEncoding,
}

impl Default for RawLineBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl RawLineBuffer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            encoding: StreamEncoding::Unknown,
        }
    }

    /// Feeds a chunk of the stream, returning the whole lines buffered so
    /// far, terminators included. A line longer than [`MAX_LINE_BYTES`] is
    /// returned in pieces, cut between two characters.
    ///
    /// The bytes are not changed (a BOM stays where it is), but the lines
    /// are found as in [`LineBuffer`]: in UTF-16 by whole code units, so
    /// that the chunks of two streams can follow each other in one pipe
    /// without a character being split.
    pub fn push(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        self.buf.extend_from_slice(data);
        if self.encoding == StreamEncoding::Unknown {
            self.encoding = detect_encoding(&self.buf)?.0;
        }
        let end = match last_line_end(&self.buf, self.encoding) {
            Some(end) => end,
            None if self.buf.len() > MAX_LINE_BYTES => {
                safe_cut(&self.buf, self.encoding, self.buf.len())
            }
            None => return None,
        };
        Some(self.buf.drain(..end).collect())
    }

    /// Returns the last, unterminated line, if any, with a terminator added.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        let mut line = std::mem::take(&mut self.buf);
        if self.encoding == StreamEncoding::Utf16Le {
            // Half a code unit at the end of the stream is not a character
            line.truncate(line.len() - line.len() % 2);
        }
        if line.is_empty() {
            return None;
        }
        match self.encoding {
            StreamEncoding::Utf16Le => line.extend_from_slice(&[b'\n', 0]),
            _ => line.push(b'\n'),
        }
        Some(line)
    }
}

/// Output stream of the wrapped process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Writer that forwards the output of the wrapped process to the log, one
/// line at a time.
pub struct LogWriter {
    lines: LineBuffer,
    stream: OutputStream,
}

impl LogWriter {
    pub fn new(stream: OutputStream) -> Self {
        Self {
            lines: LineBuffer::new(),
            stream,
        }
    }

    fn log(&self, line: &str) {
        // With --log-split stderr has a file of its own
        if self.stream == OutputStream::Stderr && write_stderr_line(line) {
            return;
        }
        tracing::info!("{}{}", SERVICE_LOG_PREFIX, line);
    }
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for line in self.lines.push(buf) {
            self.log(&line);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogWriter {
    fn drop(&mut self) {
        // The stream ended: log the last line even if it has no terminator
        if let Some(line) = self.lines.finish() {
            self.log(&line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(chunks: &[&[u8]]) -> Vec<String> {
        let mut buffer = LineBuffer::new();
        let mut lines = Vec::new();
        for chunk in chunks {
            lines.extend(buffer.push(chunk));
        }
        lines.extend(buffer.finish());
        lines
    }

    #[test]
    fn joins_lines_split_across_chunks() {
        let lines = feed(&[b"hel", b"lo wor", b"ld\nsecond", b" line\n"]);
        assert_eq!(lines, vec!["hello world", "second line"]);
    }

    #[test]
    fn keeps_utf8_characters_split_across_chunks() {
        // "è" is C3 A8, "€" is E2 82 AC
        let lines = feed(&[b"caff\xC3", b"\xA8 1\xE2\x82", b"\xAC\r\n"]);
        assert_eq!(lines, vec!["caffè 1€"]);
    }

    #[test]
    fn handles_crlf_and_skips_empty_lines() {
        let lines = feed(&[b"a\r\n\r\n", b"b\r", b"\nc"]);
        assert_eq!(lines, vec!["a", "b", "c"]);
    }

    #[test]
    fn emits_trailing_line_without_newline() {
        let mut buffer = LineBuffer::new();
        assert!(buffer.push(b"no newline").is_empty());
        assert_eq!(buffer.finish().as_deref(), Some("no newline"));
        assert_eq!(buffer.finish(), None);
    }

    #[test]
    fn falls_back_to_windows_1252() {
        let lines = feed(&[b"caf\xE9\n"]);
        assert_eq!(lines, vec!["café"]);
    }

    #[test]
    fn strips_utf8_bom() {
        let lines = feed(&[b"\xEF\xBB", b"\xBFhi\n"]);
        assert_eq!(lines, vec!["hi"]);
    }

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    #[test]
    fn decodes_utf16_split_on_odd_boundaries() {
        let mut data = vec![0xFF, 0xFE];
        data.extend(utf16("ciao è\r\nsecond 😀\r\n"));
        let chunks: Vec<&[u8]> = data.chunks(3).collect();
        assert_eq!(feed(&chunks), vec!["ciao è", "second 😀"]);
    }

    #[test]
    fn detects_utf16_without_bom() {
        let data = utf16("hello\nworld\n");
        let chunks: Vec<&[u8]> = data.chunks(1).collect();
        assert_eq!(feed(&chunks), vec!["hello", "world"]);
    }

    #[test]
    fn splits_overlong_lines_on_character_boundaries() {
        let mut data = vec![b'x'; MAX_LINE_BYTES - 1];
        data.extend("è".as_bytes()); // crosses the limit
        let lines = feed(&[&data, b"tail\n"]);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), MAX_LINE_BYTES - 1);
        assert_eq!(lines[1], "ètail");
    }

    #[test]
    fn short_first_chunks_are_not_lost() {
        assert_eq!(feed(&[b"a", b"\n"]), vec!["a"]);
        assert_eq!(feed(&[b"a"]), vec!["a"]);
    }

    #[test]
    fn raw_lines_are_forwarded_whole_and_unchanged() {
        let mut buffer = RawLineBuffer::new();
        assert_eq!(buffer.push(b"hel"), None);
        // Bytes are not decoded: CRLF and invalid UTF-8 pass through
        assert_eq!(
            buffer.push(b"lo\r\ncaf\xE9\nhalf"),
            Some(b"hello\r\ncaf\xE9\n".to_vec())
        );
        assert_eq!(buffer.push(b" line\n"), Some(b"half line\n".to_vec()));
        assert_eq!(buffer.finish(), None);
    }

    #[test]
    fn raw_trailing_line_gets_a_terminator() {
        let mut buffer = RawLineBuffer::new();
        assert_eq!(buffer.push(b"no newline"), None);
        assert_eq!(buffer.finish(), Some(b"no newline\n".to_vec()));
        assert_eq!(buffer.finish(), None);
    }

    #[test]
    fn raw_utf16_is_split_on_code_units() {
        // The example of the review: each stream ends its chunks after the
        // two bytes of the terminator, so the pipe stays aligned
        let mut out = RawLineBuffer::new();
        let mut err = RawLineBuffer::new();
        assert_eq!(out.push(&utf16("hi\n")), Some(utf16("hi\n")));
        assert_eq!(err.push(&utf16("e\n")), Some(utf16("e\n")));
        assert_eq!(out.push(&utf16("more\nhalf")), Some(utf16("more\n")));
        // Fed byte by byte, with a BOM, which is forwarded
        let mut data = vec![0xFF, 0xFE];
        data.extend(utf16("one\r\ntwo\n"));
        let mut buffer = RawLineBuffer::new();
        let mut got = Vec::new();
        for byte in &data {
            if let Some(lines) = buffer.push(&[*byte]) {
                assert_eq!(lines.len() % 2, 0);
                got.extend(lines);
            }
        }
        assert_eq!(got, data);
        assert_eq!(buffer.finish(), None);
        // The byte 0x0A inside a character (U+010A) is not a line end
        let mut buffer = RawLineBuffer::new();
        assert_eq!(buffer.push(&utf16("abc\u{010A}def")), None);
        assert_eq!(buffer.push(&utf16("\n")), Some(utf16("abc\u{010A}def\n")));
        // The last line gets a terminator of two bytes
        let mut buffer = RawLineBuffer::new();
        assert_eq!(buffer.push(&utf16("last")), None);
        assert_eq!(buffer.finish(), Some(utf16("last\n")));
    }

    #[test]
    fn raw_overlong_lines_are_cut_between_characters() {
        // UTF-8: the two bytes of the last character stay together
        let mut data = vec![b'x'; MAX_LINE_BYTES];
        data.extend("\u{e9}".as_bytes());
        let mut buffer = RawLineBuffer::new();
        let (head, tail) = data.split_at(MAX_LINE_BYTES + 1);
        let first = buffer.push(head).unwrap();
        assert_eq!(first.len(), MAX_LINE_BYTES);
        assert!(std::str::from_utf8(&first).is_ok());
        assert_eq!(buffer.push(tail), None);
        assert_eq!(buffer.finish(), Some("\u{e9}\n".as_bytes().to_vec()));
        // UTF-16: neither a code unit nor a surrogate pair is cut
        let mut data = utf16(&"x".repeat(MAX_LINE_BYTES / 2));
        data.extend(utf16("\u{1F600}"));
        let mut buffer = RawLineBuffer::new();
        let first = buffer.push(&data[..data.len() - 1]).unwrap();
        assert_eq!(first.len(), MAX_LINE_BYTES);
        assert_eq!(buffer.push(&data[data.len() - 1..]), None);
        assert_eq!(buffer.finish(), Some(utf16("\u{1F600}\n")));
    }

    #[test]
    fn raw_overlong_lines_are_not_buffered_forever() {
        let mut buffer = RawLineBuffer::new();
        assert_eq!(buffer.push(&vec![b'x'; MAX_LINE_BYTES]), None);
        assert_eq!(buffer.push(b"y").map(|b| b.len()), Some(MAX_LINE_BYTES + 1));
        assert_eq!(buffer.push(b"tail\n"), Some(b"tail\n".to_vec()));
    }
}
