//! Following one process's files across rotations.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::id::{FileId, Stat, stat, stat_file};
use crate::{rotated_files, rotated_path};

/// Bytes read at once.
const CHUNK: usize = 64 * 1024;

/// Bytes without a newline past which they are dropped as not a CRI line.
pub const MAX_UNTERMINATED: usize = 2 << 20;

/// Polls in a row a file's path is missing, its handle at its end, before
/// [`Follower::gone`].
pub const GONE_POLLS: u32 = 25;

/// Where a [`Follower`] puts the lines it reads.
pub trait Lines {
    /// A complete line, without its newline.
    fn line(&mut self, line: &[u8]);

    /// Reading stops while this is `true`; checked before each read.
    fn stopped(&self) -> bool {
        false
    }
}

/// What a [`Follower`] lost, and the errors it met, since last taken. Each
/// is logged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Losses {
    /// Runs of rotated files removed before they were read.
    pub rotated_lost: u64,
    /// Runs past [`MAX_UNTERMINATED`] bytes without a newline, dropped.
    pub overlong: u64,
    /// Failed opens, stats, listings, seeks and reads; what they would have
    /// read may be lost.
    pub read_errors: u64,
}

/// Reads one process's file by its open handle, then each file rotated after
/// it, then the file at its path, yielding complete lines in order.
///
/// - **Identity.** A file is told by its id: device and inode on Unix,
///   volume serial number and file index on Windows. When the path names
///   another file than the handle's, or the file shrank, the handle's file
///   is read to its end, then the files rotated after it in
///   [rotation order](crate::rotated_files), each opened by its id, then the
///   path's file from its start.
/// - **Losses.** When the handle's file is no longer among the rotated ones,
///   every rotated file is read. Each run of files removed before they were
///   read counts once in [`Losses::rotated_lost`]: a gap in the rotation
///   numbers, or files removed between listing and opening. When the path's
///   file was itself rotated away before the listing, its place among them
///   is unknown, and the next poll starts over. Rotated files are read only
///   to finish a handle already open.
/// - **Lines.** A file's last bytes without a newline are held for the
///   rest of the line, and taken as a line when the file is done ([`end`]);
///   past [`MAX_UNTERMINATED`] bytes they are dropped up to the next newline.
/// - **Bounds.** A [`poll`](Self::poll) reads up to a budget of bytes. After
///   [`limit`](Self::limit), reading stops at the file's length then, and at
///   each later file's length when it is opened.
/// - **Release.** Once the path has been missing and the handle at its end
///   for [`GONE_POLLS`] polls, the file is [`gone`](Self::gone): dropping the
///   follower closes it, freeing a deleted file's space.
///
/// [`end`]: Self::end
pub struct Follower {
    path: PathBuf,
    handle: Handle,
    /// The rotation number the handle's file gets: one past the newest
    /// rotated file when it was opened. `None` when unknown.
    number: Option<u64>,
    /// Polls in a row the path was missing and the handle at its end.
    gone: u32,
    /// Files opened are read up to their length when opened.
    limited: bool,
    losses: Losses,
    /// Called at named points of reading, to change files in between.
    #[cfg(test)]
    pub(crate) hook: Option<Hook>,
}

#[cfg(test)]
pub(crate) type Hook = Box<dyn FnMut(&str) + Send>;

impl Follower {
    /// Follow the file at `path`, from its start, or from its end.
    pub fn open(path: impl Into<PathBuf>, from_end: bool) -> io::Result<Self> {
        let path = path.into();
        let handle = Handle::open(&path, from_end, false)?;
        let number = rotated(&path).ok().map(|files| next_number(&files));
        Ok(Follower {
            path,
            handle,
            number,
            gone: 0,
            limited: false,
            losses: Losses::default(),
            #[cfg(test)]
            hook: None,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What was lost since last taken.
    pub fn take_losses(&mut self) -> Losses {
        std::mem::take(&mut self.losses)
    }

    /// The path has been missing, and the handle at its end, for
    /// [`GONE_POLLS`] polls.
    pub fn gone(&self) -> bool {
        self.gone >= GONE_POLLS
    }

    /// Read no further than the file's length now, and than each file
    /// rotated after it at its length when opened.
    pub fn limit(&mut self) {
        let len = stat_file(&self.handle.file).map_or(self.handle.offset, |s| s.len);
        self.handle.limit = Some(len);
        self.limited = true;
    }

    /// Read on, up to `budget` bytes per file, switching to the file now at
    /// the path once the handle's is read to its end. `true` when the budget
    /// ran out.
    pub fn poll(&mut self, budget: Option<u64>, lines: &mut impl Lines) -> bool {
        let offset = self.handle.offset;
        if self.read(budget, lines) {
            self.gone = 0;
            return true;
        }
        let at_end = self.handle.offset == offset;
        let path = stat(&self.path);
        let missing = matches!(&path, Err(err) if err.kind() == io::ErrorKind::NotFound);
        self.gone = if missing && at_end { self.gone + 1 } else { 0 };
        match path {
            Ok(s) if s.id != self.handle.id => self.rotated(budget, lines),
            Ok(s) if s.len < self.handle.offset => {
                // Truncated in place.
                self.end(lines);
                if let Err(err) = self.handle.rewind() {
                    self.read_error("seek", &err);
                }
                if self.limited {
                    self.handle.limit = Some(s.len);
                }
                self.read(budget, lines)
            }
            Ok(_) => false,
            // Rotated, and the next file not created yet; or deleted.
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => {
                self.read_error("stat", &err);
                false
            }
        }
    }

    /// The handle's file is done: its bytes after the last newline, such as a
    /// line torn by a failed write, are taken as a line.
    pub fn end(&mut self, lines: &mut impl Lines) {
        let buf = std::mem::take(&mut self.handle.buf);
        if !buf.is_empty() && !self.handle.skip_line {
            lines.line(&buf);
        }
        self.handle.skip_line = false;
    }

    /// Count the lines between the handle and its limit, or the file's end,
    /// without taking them.
    pub fn count_unread(&mut self) -> io::Result<u64> {
        self.handle.count_lines()
    }

    /// The path names another file: finish the handle's, read the rotated
    /// files written after it, then follow the path's from its start.
    ///
    /// The path is opened before the rotated files are listed, so every file
    /// between the handle's and the opened one is listed, wherever later
    /// rotations moved it; each is opened by its id. A run of files removed
    /// before they were opened is one loss.
    fn rotated(&mut self, budget: Option<u64>, lines: &mut impl Lines) -> bool {
        self.read(None, lines);
        self.end(lines);

        let next = match Handle::open(&self.path, false, self.limited) {
            Ok(next) => next,
            // Rotated again; the next file is created at the next write.
            Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
            Err(err) => {
                self.read_error("open", &err);
                return false;
            }
        };
        self.at("opened");
        if next.id != self.handle.id {
            let Some(Between {
                files,
                number,
                mut gap,
            }) = self.between(next.id)
            else {
                return false;
            };
            for (number, id) in files {
                match self.open_rotated(number, id) {
                    Some(handle) => {
                        if std::mem::take(&mut gap) {
                            self.lost();
                        }
                        self.handle = handle;
                        self.read(None, lines);
                        self.end(lines);
                    }
                    // Removed since it was listed.
                    None => gap = true,
                }
            }
            if gap {
                self.lost();
            }
            self.handle = next;
            self.number = number;
        }
        self.read(budget, lines)
    }

    /// The rotated files written after the handle's and before `next`'s.
    /// `None` when `next`'s file was rotated and removed before the listing,
    /// its place among them unknown: the next poll starts over.
    fn between(&mut self, next: FileId) -> Option<Between> {
        let mut files = match rotated(&self.path) {
            Ok(files) => files,
            Err(err) => {
                self.read_error("list", &err);
                return Some(Between {
                    files: Vec::new(),
                    number: None,
                    gap: false,
                });
            }
        };
        self.at("listed");
        // Rotated since it was opened: those after it are newer.
        let (number, oldest) = match files.iter().position(|(_, id)| *id == next) {
            Some(at) => {
                let number = files[at].0;
                files.truncate(at);
                (number, Some(files.first().map_or(number, |(n, _)| *n)))
            }
            None => {
                let at_path = stat(&self.path).is_ok_and(|s| s.id == next);
                if !at_path {
                    return None;
                }
                (next_number(&files), files.first().map(|(n, _)| *n))
            }
        };
        let gap = match files.iter().position(|(_, id)| *id == self.handle.id) {
            Some(at) => {
                files.drain(..=at);
                false
            }
            // The handle's file was read to its end and removed: a file
            // rotated between it and the oldest kept, or the next, was
            // removed unread.
            None => match (oldest, self.number) {
                (None, _) => false,
                (Some(oldest), Some(own)) => oldest > own + 1,
                (Some(_), None) => !files.is_empty(),
            },
        };
        Some(Between {
            files,
            number: Some(number),
            gap,
        })
    }

    /// Open exactly the rotation that was listed. Its inode may have been
    /// reused by a newer file after deletion, so identity alone is not enough.
    fn open_rotated(&self, number: u64, id: FileId) -> Option<Handle> {
        Handle::open(&rotated_path(&self.path, number), false, self.limited)
            .ok()
            .filter(|h| h.id == id)
    }

    /// Rotation deleted a file not yet read.
    fn lost(&mut self) {
        self.losses.rotated_lost += 1;
        tracing::warn!(
            path = %self.path.display(),
            "process log file rotated away before it was read; lines may be lost"
        );
    }

    /// Read until the end of the file or its limit, or `budget` bytes.
    /// `true` when the budget ran out.
    fn read(&mut self, budget: Option<u64>, lines: &mut impl Lines) -> bool {
        let mut read = 0u64;
        let more = loop {
            if budget.is_some_and(|b| read >= b) {
                break true;
            }
            if lines.stopped() {
                break false;
            }
            let want = match self.handle.limit {
                Some(limit) => (limit.saturating_sub(self.handle.offset) as usize).min(CHUNK),
                None => CHUNK,
            };
            if want == 0 {
                break false;
            }
            match self.handle.read(want) {
                Ok(0) => break false,
                Ok(n) => {
                    read += n as u64;
                    self.lines(lines);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    self.read_error("read", &err);
                    break false;
                }
            }
        };
        // Caught up: no buffer held while idle.
        if !more && self.handle.buf.is_empty() {
            self.handle.buf = Vec::new();
        }
        more
    }

    /// Take the complete lines read so far.
    fn lines(&mut self, lines: &mut impl Lines) {
        let buf = &mut self.handle.buf;
        let mut start = 0;
        while let Some(newline) = buf[start..].iter().position(|&b| b == b'\n') {
            if self.handle.skip_line {
                self.handle.skip_line = false;
            } else {
                lines.line(&buf[start..start + newline]);
            }
            start += newline + 1;
        }
        buf.drain(..start);
        if buf.len() > MAX_UNTERMINATED {
            self.losses.overlong += 1;
            self.handle.skip_line = true;
            buf.clear();
        }
    }

    #[cfg(test)]
    fn at(&mut self, point: &str) {
        if let Some(hook) = &mut self.hook {
            hook(point);
        }
    }

    #[cfg(not(test))]
    fn at(&mut self, _: &str) {}

    fn read_error(&mut self, op: &str, err: &io::Error) {
        self.losses.read_errors += 1;
        tracing::warn!(path = %self.path.display(), op, %err, "reading process log file failed");
    }
}

/// The rotated files between a handle's file and the next.
struct Between {
    /// Oldest first. All files before the next's when the handle's is gone.
    files: Vec<(u64, FileId)>,
    /// The rotation number the next's file gets.
    number: Option<u64>,
    /// Files before the first were removed unread.
    gap: bool,
}

/// An open process log file.
struct Handle {
    file: File,
    id: FileId,
    /// Bytes read.
    offset: u64,
    /// Bytes read past the last newline.
    buf: Vec<u8>,
    /// Dropping an overlong line until its newline.
    skip_line: bool,
    /// The offset reading stops at.
    limit: Option<u64>,
}

impl Handle {
    /// Read from its start, or from its end; when `limited`, up to its
    /// length now.
    fn open(path: &Path, from_end: bool, limited: bool) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let Stat { id, len } = stat_file(&file)?;
        let offset = if from_end {
            file.seek(SeekFrom::Start(len))?
        } else {
            0
        };
        Ok(Handle {
            file,
            id,
            offset,
            buf: Vec::new(),
            skip_line: false,
            limit: limited.then_some(len),
        })
    }

    /// Read up to `want` bytes onto `buf`.
    fn read(&mut self, want: usize) -> io::Result<usize> {
        let start = self.buf.len();
        self.buf.resize(start + want, 0);
        let read = self.file.read(&mut self.buf[start..]);
        let n = *read.as_ref().unwrap_or(&0);
        self.buf.truncate(start + n);
        self.offset += n as u64;
        read
    }

    /// Read on to the limit, or the end, counting the lines ended.
    fn count_lines(&mut self) -> io::Result<u64> {
        let mut chunk = vec![0; CHUNK];
        let mut lines = 0;
        loop {
            let want = match self.limit {
                Some(limit) => (limit.saturating_sub(self.offset) as usize).min(chunk.len()),
                None => chunk.len(),
            };
            if want == 0 {
                break;
            }
            let n = match self.file.read(&mut chunk[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            self.offset += n as u64;
            lines += chunk[..n].iter().filter(|&&b| b == b'\n').count() as u64;
        }
        // An overlong line being dropped was counted already.
        if self.skip_line && lines > 0 {
            lines -= 1;
            self.skip_line = false;
        }
        self.buf.clear();
        Ok(lines)
    }

    fn rewind(&mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.offset = 0;
        self.buf.clear();
        self.skip_line = false;
        Ok(())
    }
}

/// The rotated files of `path`, oldest first: each one's number and id.
fn rotated(path: &Path) -> io::Result<Vec<(u64, FileId)>> {
    Ok(rotated_files(path)?
        .into_iter()
        // Removed since it was listed.
        .filter_map(|(n, path)| Some((n, stat(&path).ok()?.id)))
        .collect())
}

/// The number the next rotation gives, after `files`.
fn next_number(files: &[(u64, FileId)]) -> u64 {
    files.last().map_or(1, |(n, _)| n + 1)
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::time::SystemTime;

    use super::*;
    use crate::{Stream, format_line, parse_line, rotated_path};

    /// The contents of the lines taken.
    #[derive(Default)]
    struct Collect {
        lines: Vec<String>,
        stop: bool,
    }

    impl Lines for Collect {
        fn line(&mut self, line: &[u8]) {
            let content = match parse_line(line) {
                Some(l) => String::from_utf8(l.content.to_vec()).unwrap(),
                None => format!("!{}", String::from_utf8_lossy(line)),
            };
            self.lines.push(content);
        }

        fn stopped(&self) -> bool {
            self.stop
        }
    }

    fn poll(f: &mut Follower) -> Vec<String> {
        let mut c = Collect::default();
        f.poll(None, &mut c);
        c.lines
    }

    fn append(path: &Path, bytes: &[u8]) {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn cri(lines: &[&str], partial: bool) -> Vec<u8> {
        let mut buf = Vec::new();
        for line in lines {
            format_line(
                &mut buf,
                SystemTime::now(),
                Stream::Stdout,
                partial,
                line.as_bytes(),
            );
        }
        buf
    }

    fn write(path: &Path, lines: &[&str]) {
        append(path, &cri(lines, false));
    }

    /// Rotate as a [`Writer`](crate::Writer) does, keeping `keep`; the new
    /// file gets `lines`.
    fn rotate(path: &Path, keep: usize, lines: &[&str]) {
        let rotated = rotated_files(path).unwrap();
        let next = rotated.last().map_or(1, |(n, _)| n + 1);
        std::fs::rename(path, rotated_path(path, next)).unwrap();
        for (_, old) in rotated.iter().rev().skip(keep - 1) {
            std::fs::remove_file(old).unwrap();
        }
        write(path, lines);
    }

    /// `a.log`'s follower, its first line read.
    fn following(dir: &Path) -> (Follower, PathBuf) {
        let path = dir.join("a.log");
        write(&path, &["x"]);
        let mut f = Follower::open(&path, false).unwrap();
        assert_eq!(poll(&mut f), ["x"]);
        (f, path)
    }

    fn hook(f: &mut Follower, point: &'static str, mut run: impl FnMut() + Send + 'static) {
        let mut done = false;
        f.hook = Some(Box::new(move |at| {
            if at == point && !done {
                done = true;
                run();
            }
        }));
    }

    #[test]
    fn opens_at_the_start_or_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        write(&path, &["old"]);
        let mut start = Follower::open(&path, false).unwrap();
        let mut end = Follower::open(&path, true).unwrap();
        write(&path, &["new"]);
        assert_eq!(poll(&mut start), ["old", "new"]);
        assert_eq!(poll(&mut end), ["new"]);
    }

    #[test]
    fn an_unterminated_line_waits_for_its_newline_or_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        let line = cri(&["whole"], false);
        append(&path, &line[..10]);
        assert!(poll(&mut f).is_empty());
        append(&path, &line[10..]);
        assert_eq!(poll(&mut f), ["whole"]);

        // Torn by a failed write: taken as it is once the file is done.
        append(&path, &line[..line.len() - 3]);
        assert!(poll(&mut f).is_empty());
        let mut c = Collect::default();
        f.end(&mut c);
        assert_eq!(c.lines, ["who"]);
    }

    #[test]
    fn an_overlong_unterminated_run_is_dropped_to_its_newline() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        append(&path, &vec![b'x'; MAX_UNTERMINATED + 1]);
        assert!(poll(&mut f).is_empty());
        append(&path, b"rest\n");
        write(&path, &["next"]);
        assert_eq!(poll(&mut f), ["next"]);
        assert_eq!(
            f.take_losses(),
            Losses {
                overlong: 1,
                ..Default::default()
            }
        );
        assert_eq!(f.take_losses(), Losses::default());
    }

    #[test]
    fn a_poll_reads_up_to_its_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        let lines: Vec<String> = (0..10_000).map(|i| i.to_string()).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        write(&path, &lines);
        let mut c = Collect::default();
        let mut polls = 0;
        while f.poll(Some(CHUNK as u64), &mut c) {
            polls += 1;
        }
        assert!(polls >= 3, "{polls}");
        assert_eq!(c.lines, lines);
    }

    #[test]
    fn reading_stops_while_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["y"]);
        let mut c = Collect {
            stop: true,
            ..Default::default()
        };
        assert!(!f.poll(None, &mut c));
        assert!(c.lines.is_empty());
        assert_eq!(poll(&mut f), ["y"]);
    }

    #[test]
    fn limited_reads_stop_at_the_length_then() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["y"]);
        f.limit();
        write(&path, &["late"]);
        assert_eq!(poll(&mut f), ["y"]);
        assert_eq!(f.count_unread().unwrap(), 0);
    }

    #[test]
    fn limited_files_rotated_later_are_read_to_their_length_when_opened() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        f.limit();
        rotate(&path, 3, &["y"]);
        let p = path.clone();
        hook(&mut f, "opened", move || write(&p, &["late"]));
        assert_eq!(poll(&mut f), ["y"]);
    }

    #[test]
    fn unread_lines_are_counted_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["a", "b", "c"]);
        f.limit();
        write(&path, &["late"]);
        assert_eq!(f.count_unread().unwrap(), 3);
        assert!(poll(&mut f).is_empty());
    }

    #[test]
    fn a_file_truncated_in_place_is_read_from_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        std::fs::write(&path, b"").unwrap();
        assert!(poll(&mut f).is_empty());
        write(&path, &["y"]);
        assert_eq!(poll(&mut f), ["y"]);
    }

    /// The handle's file deleted while open: readable on Unix only.
    #[cfg(unix)]
    #[test]
    fn a_deleted_file_is_gone_after_its_polls() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["last"]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(poll(&mut f), ["last"]);
        for _ in 0..GONE_POLLS {
            assert!(!f.gone());
            assert!(poll(&mut f).is_empty());
        }
        assert!(f.gone());
    }

    #[test]
    fn a_file_back_at_its_path_is_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        std::fs::remove_file(&path).unwrap();
        for _ in 1..GONE_POLLS {
            poll(&mut f);
        }
        write(&path, &["back"]);
        assert_eq!(poll(&mut f), ["back"]);
        assert!(!f.gone());
    }

    /// The handle's file deleted while open: readable on Unix only.
    #[cfg(unix)]
    #[test]
    fn rotating_without_keeping_files_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["x2"]);
        std::fs::remove_file(&path).unwrap();
        write(&path, &["y"]);
        assert_eq!(poll(&mut f), ["x2", "y"]);
        assert_eq!(f.take_losses(), Losses::default());
    }

    #[test]
    fn rotated_files_are_read_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["x2"]);
        rotate(&path, 3, &["y"]);
        rotate(&path, 3, &["z"]);
        write(&path, &["z2"]);
        assert_eq!(poll(&mut f), ["x2", "y", "z", "z2"]);
        assert_eq!(f.take_losses(), Losses::default());
    }

    #[test]
    fn a_rotation_while_listing_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        rotate(&path, 3, &["y"]);
        let p = path.clone();
        hook(&mut f, "listed", move || rotate(&p, 3, &["z"]));
        let mut got = poll(&mut f);
        got.extend(poll(&mut f));
        assert_eq!(got, ["y", "z"]);
    }

    #[test]
    fn a_rotation_after_opening_the_path_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        rotate(&path, 3, &["y"]);
        let p = path.clone();
        hook(&mut f, "opened", move || rotate(&p, 3, &["z"]));
        let mut got = poll(&mut f);
        got.extend(poll(&mut f));
        assert_eq!(got, ["y", "z"]);
    }

    #[test]
    fn a_rotation_while_reading_rotated_files_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        rotate(&path, 4, &["y"]);
        rotate(&path, 4, &["z"]);
        let p = path.clone();
        hook(&mut f, "listed", move || rotate(&p, 4, &["w"]));
        let mut got = poll(&mut f);
        got.extend(poll(&mut f));
        assert_eq!(got, ["y", "z", "w"]);
    }

    /// The handle's file deleted while open: readable on Unix only.
    #[cfg(unix)]
    #[test]
    fn rotating_the_handles_file_away_loses_nothing_while_the_next_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["x2"]);
        for lines in [["y"], ["z"], ["w"]] {
            rotate(&path, 2, &lines);
        }
        assert_eq!(poll(&mut f), ["x2", "y", "z", "w"]);
        assert_eq!(f.take_losses(), Losses::default());
    }

    /// The handle's file deleted while open: readable on Unix only.
    #[cfg(unix)]
    #[test]
    fn falling_behind_rotation_reads_the_rotated_files_left() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        write(&path, &["x2"]);
        for lines in [["y"], ["z"], ["w"], ["v"]] {
            rotate(&path, 2, &lines);
        }
        assert_eq!(poll(&mut f), ["x2", "z", "w", "v"]);
        assert_eq!(f.take_losses().rotated_lost, 1);
    }

    /// The handle's file removed while open: readable on Unix only.
    #[cfg(unix)]
    #[test]
    fn a_next_file_rotated_away_before_listing_keeps_the_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        rotate(&path, 1, &["y"]);
        let p = path.clone();
        hook(&mut f, "opened", move || {
            rotate(&p, 1, &["z"]);
            rotate(&p, 1, &["w"]);
        });
        let mut got = poll(&mut f);
        got.extend(poll(&mut f));
        assert_eq!(got, ["z", "w"]);
        assert_eq!(f.take_losses().rotated_lost, 1);
    }

    /// The handle's file removed while open: readable on Unix only.
    #[cfg(unix)]
    #[test]
    fn files_removed_before_a_next_rotated_since_opening_are_lost() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        rotate(&path, 1, &["y"]);
        rotate(&path, 1, &["z"]);
        let p = path.clone();
        hook(&mut f, "opened", move || rotate(&p, 1, &["w"]));
        let mut got = poll(&mut f);
        got.extend(poll(&mut f));
        assert_eq!(got, ["z", "w"]);
        assert_eq!(f.take_losses().rotated_lost, 1);
    }

    #[test]
    fn removed_files_in_a_row_are_one_loss() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        for lines in [["y"], ["z"], ["w"], ["v"]] {
            rotate(&path, 5, &lines);
        }
        let p = path.clone();
        hook(&mut f, "listed", move || {
            for n in [2, 3, 4] {
                std::fs::remove_file(rotated_path(&p, n)).unwrap();
            }
        });
        assert_eq!(poll(&mut f), ["v"]);
        assert_eq!(f.take_losses().rotated_lost, 1);
    }

    #[test]
    fn removed_files_apart_are_a_loss_each() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        for lines in [["y"], ["z"], ["w"], ["v"]] {
            rotate(&path, 5, &lines);
        }
        let p = path.clone();
        hook(&mut f, "listed", move || {
            for n in [2, 4] {
                std::fs::remove_file(rotated_path(&p, n)).unwrap();
            }
        });
        assert_eq!(poll(&mut f), ["z", "v"]);
        assert_eq!(f.take_losses().rotated_lost, 2);
    }

    #[test]
    fn a_rotated_file_removed_after_listing_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let (mut f, path) = following(dir.path());
        rotate(&path, 4, &["y"]);
        rotate(&path, 4, &["z"]);
        let p = path.clone();
        hook(&mut f, "listed", move || {
            std::fs::remove_file(rotated_path(&p, 2)).unwrap()
        });
        assert_eq!(poll(&mut f), ["z"]);
        assert_eq!(f.take_losses().rotated_lost, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_deleted_rotations_identity_does_not_select_a_newer_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let (f, path) = following(dir.path());
        rotate(&path, 1, &["y"]);
        rotate(&path, 1, &["z"]);
        rotate(&path, 1, &["w"]);
        let newer_id = stat(&rotated_path(&path, 3)).unwrap().id;

        // Model inode reuse: the cached identity for deleted rotation 2 now
        // belongs to rotation 3. Do not depend on the OS actually recycling it.
        assert!(f.open_rotated(2, newer_id).is_none());
        assert!(f.open_rotated(3, newer_id).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_rotation_must_still_match_its_listed_identity() {
        let dir = tempfile::tempdir().unwrap();
        let (f, path) = following(dir.path());
        rotate(&path, 2, &["y"]);
        let id = stat(&rotated_path(&path, 1)).unwrap().id;
        // Keep the original handle alive so its identity cannot be recycled.
        let original = File::open(rotated_path(&path, 1)).unwrap();
        std::fs::remove_file(rotated_path(&path, 1)).unwrap();
        write(&rotated_path(&path, 1), &["replacement"]);

        assert!(f.open_rotated(1, id).is_none());
        drop(original);
    }
}
