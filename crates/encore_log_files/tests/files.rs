//! A [`Writer`] and a [`Follower`] on the same files.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use encore_log_files::{
    Follower, Lines, Losses, Stream, Writer, file_name, parse_line, rotated_files,
};

/// Each line taken: its content, `P` pieces marked with a trailing `…`;
/// lines that do not parse as `!<bytes>`.
#[derive(Default)]
struct Collect(Vec<String>);

impl Lines for Collect {
    fn line(&mut self, line: &[u8]) {
        self.0.push(match parse_line(line) {
            Some(l) => {
                let content = String::from_utf8(l.content.to_vec()).unwrap();
                if l.partial {
                    format!("{content}…")
                } else {
                    content
                }
            }
            None => format!("!{}", String::from_utf8_lossy(line)),
        });
    }
}

fn line(w: &mut Writer, content: &str) {
    w.line(SystemTime::now(), Stream::Stdout, false, content.as_bytes());
    w.flush();
}

/// Poll until a poll leaves nothing unread.
fn poll(f: &mut Follower, c: &mut Collect) {
    while f.poll(Some(64 << 10), c) {}
}

#[cfg(unix)]
fn numbered(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|i| i.to_string()).collect()
}

#[test]
fn lines_round_trip_across_rotations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(file_name("frontend:web"));
    let mut w = Writer::new(&path, 100, 1000);
    line(&mut w, "first");
    let mut f = Follower::open(&path, false).unwrap();
    let mut c = Collect::default();
    let mut want = vec!["first".to_string()];
    // Polled after every line, then less and less often: many rotations a
    // poll.
    for (i, every) in (0..3000).map(|i| (i, 1 + i / 100)) {
        if i % 50 == 0 {
            // A line in pieces, across a rotation.
            w.line(SystemTime::now(), Stream::Stderr, true, b"piece");
            w.flush();
            w.rotate();
            want.push("piece…".into());
        }
        line(&mut w, &i.to_string());
        want.push(i.to_string());
        if i % every == 0 {
            poll(&mut f, &mut c);
        }
    }
    poll(&mut f, &mut c);
    assert_eq!(c.0, want);
    assert_eq!(f.take_losses(), Losses::default());
    assert_eq!(w.dropped(), 0);
    assert!(rotated_files(&path).unwrap().len() > 100);
}

#[test]
fn a_restarted_writer_appends_after_a_torn_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("svc.log");
    let mut f = {
        let mut w = Writer::new(&path, u64::MAX, 2);
        line(&mut w, "a");
        let f = Follower::open(&path, false).unwrap();
        // A write that failed after a few bytes, then the process stopped.
        drop(w);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"2016-10")
            .unwrap();
        f
    };
    let mut c = Collect::default();
    poll(&mut f, &mut c);
    assert_eq!(c.0, ["a"]);
    let mut w = Writer::new(&path, u64::MAX, 2);
    line(&mut w, "b");
    poll(&mut f, &mut c);
    assert_eq!(c.0, ["a", "!2016-10", "b"]);
}

#[test]
fn a_torn_last_line_is_taken_when_its_file_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("svc.log");
    let mut w = Writer::new(&path, u64::MAX, 2);
    line(&mut w, "a");
    let mut f = Follower::open(&path, false).unwrap();
    let mut torn = Vec::new();
    encore_log_files::format_line(&mut torn, SystemTime::now(), Stream::Stdout, false, b"cut");
    torn.truncate(torn.len() - 2);
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&torn)
        .unwrap();
    w.rotate();
    line(&mut w, "b");
    let mut c = Collect::default();
    poll(&mut f, &mut c);
    assert_eq!(c.0, ["a", "cu", "b"]);
}

/// The handle's file removed while open: readable on Unix only.
#[cfg(unix)]
#[test]
fn keeping_no_rotated_files_loses_nothing_polled_every_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("svc.log");
    let mut w = Writer::new(&path, 100, 0);
    line(&mut w, "0");
    let mut f = Follower::open(&path, false).unwrap();
    let mut c = Collect::default();
    for i in 1..200 {
        line(&mut w, &i.to_string());
        if i % 2 == 0 {
            poll(&mut f, &mut c);
        }
    }
    poll(&mut f, &mut c);
    assert_eq!(c.0, numbered(0..200));
    assert!(rotated_files(&path).unwrap().is_empty());
    assert_eq!(f.take_losses(), Losses::default());
}

/// Every line in a file of its own, `rotations` lines between polls,
/// keeping two rotated files: what a poll reads, and its losses.
/// The handle's file removed while open: readable on Unix only.
#[cfg(unix)]
#[test]
fn gaps_are_counted_once_each() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("svc.log");
    let mut w = Writer::new(&path, 1, 2);
    let mut next = 0;
    line(&mut w, "0");
    let mut f = Follower::open(&path, false).unwrap();
    let mut c = Collect::default();
    poll(&mut f, &mut c);
    assert_eq!(c.0, ["0"]);
    for rotations in [1usize, 2, 3, 4, 5, 9, 3, 4, 1] {
        let first = next + 1;
        for _ in 0..rotations {
            next += 1;
            line(&mut w, &next.to_string());
        }
        let mut c = Collect::default();
        poll(&mut f, &mut c);
        // Kept: the handle's file (its rest, read already), the two newest
        // rotated, and the current one.
        let lost = rotations.saturating_sub(3);
        let want: Vec<String> = (first + lost..=next).map(|i| i.to_string()).collect();
        assert_eq!(c.0, want, "{rotations} rotations");
        let losses = f.take_losses();
        assert_eq!(
            losses.rotated_lost,
            u64::from(lost > 0),
            "{rotations} rotations"
        );
        assert_eq!(
            losses,
            Losses {
                rotated_lost: losses.rotated_lost,
                ..Default::default()
            }
        );
    }
}

/// Writes lines `1..=lines`, restarting the writer every 1000, while `f`
/// is polled on another thread; what `f` took, and lost. Each line is its
/// number, every tenth a piece and an empty `F` line.
fn race(
    path: &Path,
    max_bytes: u64,
    keep: usize,
    lines: usize,
    mut f: Follower,
) -> (Vec<String>, Losses) {
    let done = Arc::new(AtomicBool::new(false));
    let follower = std::thread::spawn({
        let done = done.clone();
        move || {
            let mut c = Collect::default();
            let mut losses = Losses::default();
            loop {
                let last = done.load(Ordering::Acquire);
                poll(&mut f, &mut c);
                let l = f.take_losses();
                losses.rotated_lost += l.rotated_lost;
                losses.overlong += l.overlong;
                losses.read_errors += l.read_errors;
                if last {
                    break;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            f.end(&mut c);
            (c.0, losses)
        }
    });
    let mut w = Writer::new(path, max_bytes, keep);
    for i in 1..=lines {
        if i % 1000 == 0 {
            // Restarted.
            w = Writer::new(path, max_bytes, keep);
        }
        let now = SystemTime::now();
        if i % 10 == 0 {
            w.line(now, Stream::Stdout, true, format!("{i}").as_bytes());
            w.line(now, Stream::Stdout, false, b"");
        } else {
            w.line(now, Stream::Stdout, false, i.to_string().as_bytes());
        }
        w.flush();
        if i % 100 == 0 {
            std::thread::sleep(Duration::from_micros(100));
        }
    }
    assert_eq!(w.dropped(), 0);
    done.store(true, Ordering::Release);
    follower.join().unwrap()
}

/// What `race` writes after a first line `0`, as [`Collect`] takes it.
fn written(lines: usize) -> Vec<String> {
    let mut out = vec!["0".to_string()];
    for i in 1..=lines {
        if i % 10 == 0 {
            out.extend([format!("{i}…"), String::new()]);
        } else {
            out.push(i.to_string());
        }
    }
    out
}

/// The numbers of the lines `race` wrote, as read. A gap may part a piece
/// from its `F` line.
#[cfg(unix)]
fn numbers(got: &[String]) -> Vec<usize> {
    got.iter()
        .filter(|l| !l.is_empty())
        .map(|l| l.trim_end_matches('…').parse().unwrap())
        .collect()
}

#[test]
fn a_writer_racing_a_follower_loses_nothing_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("svc.log");
    let mut w = Writer::new(&path, 4096, 10_000);
    line(&mut w, "0");
    let f = Follower::open(&path, false).unwrap();
    let (got, losses) = race(&path, 4096, 10_000, 20_000, f);
    assert_eq!(got, written(20_000));
    assert_eq!(losses, Losses::default());
}

/// Rotated files removed while open: readable on Unix only.
#[cfg(unix)]
#[test]
fn a_writer_outrunning_a_follower_has_every_gap_counted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("svc.log");
    let mut w = Writer::new(&path, 256, 1);
    line(&mut w, "0");
    let f = Follower::open(&path, false).unwrap();
    let (got, losses) = race(&path, 256, 1, 20_000, f);
    let got = numbers(&got);
    assert_eq!(got.first(), Some(&0));
    assert_eq!(got.last(), Some(&20_000));
    let gaps = got.windows(2).filter(|p| p[1] != p[0] + 1).count() as u64;
    if let Some(at) = got.windows(2).position(|p| p[1] <= p[0]) {
        panic!(
            "in order, once each: at index {at}, nearby lines {:?}; {losses:?}",
            &got[at.saturating_sub(5)..(at + 7).min(got.len())]
        );
    }
    assert_eq!(losses.read_errors, 0);
    assert_eq!(gaps, losses.rotated_lost, "{losses:?}");
}
