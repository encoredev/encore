//! Writing one process's file.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::{Stream, line::format_tagged_line, rotated_files, rotated_path};

/// Appends CRI lines to one process's file, rotating it by size. Synchronous;
/// lines are buffered until [`flush`](Self::flush).
///
/// - **Rotation.** Before a line would take the file past `max_bytes`, the
///   file is renamed to the next rotation number ([`rotated_path`]: `.1`,
///   `.2`, …, the highest the newest), the rotated files past the newest
///   `keep` are removed, and the next write creates a new file. With `keep`
///   0 the file is removed instead. A line is never split across files; one
///   longer than `max_bytes` gets a file to itself. A failed rotation loses
///   nothing: the file keeps growing until one succeeds.
/// - **Errors.** A failed open or write drops the lines being written,
///   counted in [`dropped`](Self::dropped); the first failure in a row is
///   logged, and the next write retries. A write that failed midway may leave
///   a torn line, a prefix of a record. The next write starts on a new line,
///   after a restart too (a file opened ending mid-line is torn), so the tear
///   damages that line only: torn in its header it fails
///   [`parse_line`](crate::parse_line), torn in its content it parses with
///   the content cut short.
pub struct Writer {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    /// `None` until opened, and after a failure or rotation.
    file: Option<File>,
    /// Bytes in the file plus `pending`.
    size: u64,
    /// Lines not yet written.
    pending: Vec<u8>,
    pending_lines: u64,
    scratch: Vec<u8>,
    /// A write failed; the file may end mid-line.
    torn: bool,
    /// The last operation failed; later failures are not logged.
    failing: bool,
    /// Lines dropped on errors.
    dropped: u64,
}

impl Writer {
    /// The file at `path`, rotated at `max_bytes`, keeping `keep` rotated
    /// files. Opened, and its directory created, at the first line.
    pub fn new(path: impl Into<PathBuf>, max_bytes: u64, keep: usize) -> Self {
        Writer {
            path: path.into(),
            max_bytes,
            keep,
            file: None,
            size: 0,
            pending: Vec::new(),
            pending_lines: 0,
            scratch: Vec::new(),
            torn: false,
            failing: false,
            dropped: 0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lines dropped on errors so far.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Buffer a line, rotating first if it would not fit. `content` must not
    /// contain `\n`.
    pub fn line(&mut self, time: SystemTime, stream: Stream, partial: bool, content: &[u8]) {
        self.tagged_line(time, stream, partial, content, None);
    }

    /// Buffer a line with an optional trusted process instance tag.
    pub fn tagged_line(
        &mut self,
        time: SystemTime,
        stream: Stream,
        partial: bool,
        content: &[u8],
        instance: Option<&str>,
    ) {
        let instance = instance.filter(|id| crate::line::valid_instance(id));
        // Open first so rotation knows the size of a file left by an earlier
        // run. While failing, the flush's open is the one retry.
        if self.file.is_none()
            && !self.failing
            && let Err(err) = self.open()
        {
            self.fail("open", &err);
        }
        let mut line = std::mem::take(&mut self.scratch);
        line.clear();
        format_tagged_line(&mut line, time, stream, partial, content, instance);
        if self.size > 0 && self.size + line.len() as u64 > self.max_bytes {
            self.rotate();
        }
        self.size += line.len() as u64;
        self.pending.extend_from_slice(&line);
        self.pending_lines += 1;
        self.scratch = line;
    }

    /// Write the buffered lines in one write, or drop and count them.
    pub fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        match self.write_pending() {
            Ok(()) => {
                if self.failing {
                    tracing::info!(path = %self.path.display(), "process log file writable again");
                    self.failing = false;
                }
            }
            Err(err) => {
                self.dropped += self.pending_lines;
                self.file = None;
                self.size = self.size.saturating_sub(self.pending.len() as u64);
                self.fail("write", &err);
            }
        }
        self.pending.clear();
        self.pending_lines = 0;
    }

    /// Write the buffered lines, then move the file to the next rotation
    /// number. The next write creates a new file.
    pub fn rotate(&mut self) {
        self.flush();
        self.file = None;
        match rotate(&self.path, self.keep) {
            Ok(()) => {
                self.size = 0;
                self.torn = false;
            }
            // Reopened at the next write, appending to the old file.
            Err(err) => self.fail("rotate", &err),
        }
    }

    fn write_pending(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            self.open()?;
        }
        let file = self.file.as_mut().expect("opened above");
        if self.torn {
            file.write_all(b"\n")?;
            self.torn = false;
        }
        // Torn until proven otherwise.
        self.torn = true;
        file.write_all(&self.pending)?;
        self.torn = false;
        Ok(())
    }

    /// Open the file for appending, taking its size.
    fn open(&mut self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        let len = file.metadata()?.len();
        // Torn by a write that failed before a restart, or in an earlier run.
        self.torn = ends_mid_line(&mut file, len)?;
        self.size = len + self.pending.len() as u64;
        self.file = Some(file);
        Ok(())
    }

    fn fail(&mut self, op: &str, err: &io::Error) {
        if !self.failing {
            tracing::warn!(path = %self.path.display(), op, %err, "process log file failed; dropping lines");
            self.failing = true;
        }
    }
}

/// Whether `file`, `len` bytes long, ends mid-line.
fn ends_mid_line(file: &mut File, len: u64) -> io::Result<bool> {
    if len == 0 {
        return Ok(false);
    }
    let mut last = [0];
    file.seek(SeekFrom::Start(len - 1))?;
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

/// Moves the file at `path` to the next rotation number, then removes the
/// rotated files older than the newest `keep`.
fn rotate(path: &Path, keep: usize) -> io::Result<()> {
    let ignore_missing = |result: io::Result<()>| match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    if keep == 0 {
        return ignore_missing(std::fs::remove_file(path));
    }
    let rotated = rotated_files(path)?;
    let next = rotated.last().map_or(1, |(n, _)| n + 1);
    match std::fs::rename(path, rotated_path(path, next)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    // The file is rotated; one left behind only takes space.
    for (_, old) in rotated.iter().rev().skip(keep - 1) {
        if let Err(err) = ignore_missing(std::fs::remove_file(old)) {
            tracing::warn!(path = %old.display(), %err, "remove a rotated process log file");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_line;

    fn read(path: &Path) -> Vec<String> {
        std::fs::read(path)
            .unwrap()
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| String::from_utf8(parse_line(l).unwrap().content.to_vec()).unwrap())
            .collect()
    }

    fn write(w: &mut Writer, content: &str) {
        w.line(SystemTime::now(), Stream::Stdout, false, content.as_bytes());
        w.flush();
    }

    #[test]
    fn rotates_keeping_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        let mut w = Writer::new(&path, 100, 2);
        // Each line is ~45 bytes, so two fit a file.
        for i in 0..7 {
            write(&mut w, &format!("line-{i}"));
        }
        assert_eq!(read(&path), ["line-6"]);
        assert_eq!(read(&dir.path().join("svc.log.3")), ["line-4", "line-5"]);
        assert_eq!(read(&dir.path().join("svc.log.2")), ["line-2", "line-3"]);
        assert!(!dir.path().join("svc.log.1").exists());
        assert_eq!(w.dropped(), 0);
    }

    #[test]
    fn a_line_is_never_split_across_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        let mut w = Writer::new(&path, 100, 10);
        let long = "x".repeat(150);
        // Buffered together, written to two files.
        w.line(SystemTime::now(), Stream::Stdout, false, b"a");
        w.line(SystemTime::now(), Stream::Stdout, false, long.as_bytes());
        w.line(SystemTime::now(), Stream::Stdout, false, b"b");
        w.flush();
        assert_eq!(read(&dir.path().join("svc.log.1")), ["a"]);
        assert_eq!(read(&dir.path().join("svc.log.2")), [long]);
        assert_eq!(read(&path), ["b"]);
    }

    #[test]
    fn keep_zero_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        let mut w = Writer::new(&path, 1, 0);
        for i in 0..3 {
            write(&mut w, &format!("{i}"));
        }
        assert_eq!(read(&path), ["2"]);
        assert!(!dir.path().join("svc.log.1").exists());
    }

    #[test]
    fn a_torn_line_is_ended_before_the_next_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        let mut w = Writer::new(&path, u64::MAX, 2);
        write(&mut w, "a");
        // Simulate a write that failed after a few bytes.
        w.file.as_mut().unwrap().write_all(b"2016-10").unwrap();
        w.torn = true;
        write(&mut w, "b");
        // And one that failed inside the content.
        w.file
            .as_mut()
            .unwrap()
            .write_all(b"2016-10-06T00:17:09Z stdout F cu")
            .unwrap();
        w.torn = true;
        write(&mut w, "c");

        let bytes = std::fs::read(&path).unwrap();
        let lines: Vec<_> = bytes.split(|&b| b == b'\n').collect();
        assert_eq!(lines.len(), 6, "{:?}", String::from_utf8_lossy(&bytes));
        assert_eq!(parse_line(lines[0]).unwrap().content, b"a");
        assert_eq!(parse_line(lines[1]), None);
        assert_eq!(parse_line(lines[2]).unwrap().content, b"b");
        assert_eq!(parse_line(lines[3]).unwrap().content, b"cu");
        assert_eq!(parse_line(lines[4]).unwrap().content, b"c");
    }

    #[test]
    fn a_torn_line_is_ended_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        {
            let mut w = Writer::new(&path, u64::MAX, 2);
            write(&mut w, "a");
            // A write that failed after a few bytes, then the process stopped.
            w.file.as_mut().unwrap().write_all(b"2016-10").unwrap();
        }
        let mut w = Writer::new(&path, u64::MAX, 2);
        write(&mut w, "b");

        let bytes = std::fs::read(&path).unwrap();
        let lines: Vec<_> = bytes.split(|&b| b == b'\n').collect();
        assert_eq!(lines.len(), 4, "{:?}", String::from_utf8_lossy(&bytes));
        assert_eq!(parse_line(lines[0]).unwrap().content, b"a");
        assert_eq!(parse_line(lines[1]), None);
        assert_eq!(parse_line(lines[2]).unwrap().content, b"b");
    }

    #[test]
    fn rotation_counts_a_file_left_by_an_earlier_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        std::fs::write(&path, vec![b'x'; 90]).unwrap();
        let mut w = Writer::new(&path, 100, 1);
        write(&mut w, "new");
        assert_eq!(
            std::fs::read(dir.path().join("svc.log.1")).unwrap().len(),
            90
        );
        assert_eq!(read(&path), ["new"]);
    }

    #[test]
    fn rotation_continues_the_numbers_of_an_earlier_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.log");
        std::fs::write(rotated_path(&path, 7), b"").unwrap();
        let mut w = Writer::new(&path, u64::MAX, 2);
        write(&mut w, "a");
        w.rotate();
        let numbers: Vec<u64> = rotated_files(&path).unwrap().iter().map(|f| f.0).collect();
        assert_eq!(numbers, [7, 8]);
        assert_eq!(read(&rotated_path(&path, 8)), ["a"]);
        assert!(!path.exists(), "created at the next write");
    }

    #[test]
    fn write_errors_drop_and_count_lines_then_recover() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the directory should be.
        let blocked = dir.path().join("logs");
        std::fs::write(&blocked, b"").unwrap();
        let path = blocked.join("svc.log");
        let mut w = Writer::new(&path, u64::MAX, 2);
        w.line(SystemTime::now(), Stream::Stdout, false, b"a");
        w.line(SystemTime::now(), Stream::Stdout, false, b"b");
        w.flush();
        write(&mut w, "c");
        assert_eq!(w.dropped(), 3);

        std::fs::remove_file(&blocked).unwrap();
        write(&mut w, "d");
        assert_eq!(read(&path), ["d"]);
        assert_eq!(w.dropped(), 3);
    }
}
