//! Joining a stream's `P` pieces with the `F` line that ends them.
//!
//! Pieces from different launches never join, even in the same file.

use std::time::{Duration, Instant, SystemTime};

use encore_log_files::{CriLine, Stream};

/// The lines of one process log file and those rotated before it: both
/// streams' unfinished pieces.
pub(crate) struct Joiner {
    max_line: usize,
    /// Per stream: stdout, stderr.
    pending: [Option<Pending>; 2],
}

struct Pending {
    /// The first piece's read time.
    time: SystemTime,
    /// When the last piece was taken.
    last: Instant,
    content: Vec<u8>,
    service_instance_id: Option<Box<str>>,
}

impl Joiner {
    /// Joined lines are emitted once they reach `max_line` bytes, even
    /// without their `F` line; the rest is the next line.
    pub(crate) fn new(max_line: usize) -> Self {
        Joiner {
            max_line,
            pending: [None, None],
        }
    }

    /// Take one CRI line, at `now`; `emit` gets each line it completes, with
    /// its first piece's read time.
    pub(crate) fn push(
        &mut self,
        line: CriLine<'_>,
        service_instance_id: Option<&str>,
        now: Instant,
        mut emit: impl FnMut(SystemTime, Stream, &[u8], Option<&str>),
    ) {
        let slot = &mut self.pending[index(line.stream)];
        if slot.as_ref().is_some_and(|p| {
            p.service_instance_id.as_deref() != service_instance_id
                || p.content.len() + line.content.len() > self.max_line
        }) {
            let p = slot.take().expect("checked above");
            emit(
                p.time,
                line.stream,
                &p.content,
                p.service_instance_id.as_deref(),
            );
        }
        match (slot.as_mut(), line.partial) {
            (None, false) => emit(line.time, line.stream, line.content, service_instance_id),
            (None, true) => {
                *slot = Some(Pending {
                    time: line.time,
                    last: now,
                    content: line.content.to_vec(),
                    service_instance_id: service_instance_id.map(Box::from),
                })
            }
            (Some(p), partial) => {
                p.content.extend_from_slice(line.content);
                p.last = now;
                if !partial || p.content.len() >= self.max_line {
                    let p = slot.take().expect("matched above");
                    emit(
                        p.time,
                        line.stream,
                        &p.content,
                        p.service_instance_id.as_deref(),
                    );
                }
            }
        }
    }

    /// Emit, as its own line, each stream's pieces that took no piece for
    /// `idle` by `now`: the `F` line ending them may never come, and must
    /// not join them to an unrelated line.
    pub(crate) fn expire(
        &mut self,
        now: Instant,
        idle: Duration,
        mut emit: impl FnMut(SystemTime, Stream, &[u8], Option<&str>),
    ) {
        for stream in [Stream::Stdout, Stream::Stderr] {
            let slot = &mut self.pending[index(stream)];
            if slot
                .as_ref()
                .is_some_and(|p| now.saturating_duration_since(p.last) >= idle)
            {
                let p = slot.take().expect("checked above");
                emit(p.time, stream, &p.content, p.service_instance_id.as_deref());
            }
        }
    }

    /// Emit the pieces no `F` line ended, each as its own line: stdout's,
    /// then stderr's. The process manager ends a stream's rest with `F`;
    /// a last `P` is left by a dropped write, a process still writing, or
    /// an older writer.
    pub(crate) fn finish(&mut self, mut emit: impl FnMut(SystemTime, Stream, &[u8], Option<&str>)) {
        for stream in [Stream::Stdout, Stream::Stderr] {
            if let Some(p) = self.pending[index(stream)].take() {
                emit(p.time, stream, &p.content, p.service_instance_id.as_deref());
            }
        }
    }
}

fn index(stream: Stream) -> usize {
    match stream {
        Stream::Stdout => 0,
        Stream::Stderr => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: Stream = Stream::Stdout;
    const ERR: Stream = Stream::Stderr;

    fn at(s: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(s)
    }

    fn line(time: u64, stream: Stream, partial: bool, content: &[u8]) -> CriLine<'_> {
        CriLine {
            time: at(time),
            stream,
            partial,
            instance: None,
            content,
        }
    }

    /// The joined lines of `lines`, then of the pieces left.
    fn join(max: usize, lines: &[CriLine<'_>]) -> Vec<(u64, Stream, String)> {
        let mut joiner = Joiner::new(max);
        let mut out = Vec::new();
        let mut emit = |time: SystemTime, stream, content: &[u8], _: Option<&str>| {
            let secs = time.duration_since(SystemTime::UNIX_EPOCH).unwrap();
            out.push((
                secs.as_secs(),
                stream,
                String::from_utf8(content.to_vec()).unwrap(),
            ))
        };
        let now = Instant::now();
        for l in lines {
            joiner.push(*l, None, now, &mut emit);
        }
        joiner.finish(&mut emit);
        out
    }

    #[test]
    fn full_lines_pass_through() {
        assert_eq!(
            join(100, &[line(1, OUT, false, b"a"), line(2, ERR, false, b"")]),
            [(1, OUT, "a".into()), (2, ERR, "".into())]
        );
    }

    #[test]
    fn pieces_join_with_their_full_line_per_stream() {
        assert_eq!(
            join(
                100,
                &[
                    line(1, OUT, true, b"he"),
                    line(2, ERR, true, b"oo"),
                    line(3, OUT, true, b"ll"),
                    line(4, ERR, false, b"ps"),
                    line(5, OUT, false, b"o"),
                ]
            ),
            [(2, ERR, "oops".into()), (1, OUT, "hello".into())]
        );
    }

    #[test]
    fn unfinished_pieces_are_emitted_at_the_end() {
        assert_eq!(
            join(
                100,
                &[
                    line(1, ERR, true, b"tail"),
                    line(2, OUT, true, b"rest"),
                    line(3, OUT, true, b"!"),
                ]
            ),
            [(2, OUT, "rest!".into()), (1, ERR, "tail".into())]
        );
    }

    #[test]
    fn trailing_pieces_past_the_cap_are_emitted_in_parts() {
        assert_eq!(
            join(
                4,
                &[
                    line(1, OUT, true, b"abc"),
                    line(2, OUT, true, b"def"),
                    line(3, ERR, true, b"g"),
                ]
            ),
            [
                (1, OUT, "abc".into()),
                (2, OUT, "def".into()),
                (3, ERR, "g".into())
            ]
        );
    }

    #[test]
    fn a_line_past_the_cap_is_emitted_in_parts() {
        assert_eq!(
            join(
                4,
                &[
                    line(1, OUT, true, b"abc"),
                    line(2, OUT, true, b"de"),
                    line(3, OUT, true, b"fg"),
                    line(4, OUT, false, b"h"),
                ]
            ),
            [
                (1, OUT, "abc".into()),
                (2, OUT, "defg".into()),
                (4, OUT, "h".into())
            ]
        );
    }

    #[test]
    fn idle_pieces_are_a_line_of_their_own() {
        let mut joiner = Joiner::new(100);
        let mut out = Vec::new();
        let mut emit = |_: SystemTime, stream, content: &[u8], _: Option<&str>| {
            out.push((stream, String::from_utf8(content.to_vec()).unwrap()))
        };
        let t0 = Instant::now();
        let idle = Duration::from_secs(5);
        joiner.push(line(1, OUT, true, b"he"), None, t0, &mut emit);
        joiner.push(line(2, ERR, true, b"oo"), None, t0 + idle, &mut emit);
        joiner.push(line(3, ERR, true, b"ps"), None, t0 + idle, &mut emit);
        joiner.expire(t0 + idle, idle, &mut emit);
        joiner.push(
            line(4, OUT, false, b"unrelated"),
            None,
            t0 + idle,
            &mut emit,
        );
        joiner.push(line(5, ERR, false, b"!"), None, t0 + idle, &mut emit);
        assert_eq!(
            out,
            [
                (OUT, "he".into()),
                (OUT, "unrelated".into()),
                (ERR, "oops!".into())
            ]
        );
    }
}
