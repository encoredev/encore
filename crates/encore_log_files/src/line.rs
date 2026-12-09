//! The CRI line format, the one kubelet writes for containerd and CRI-O:
//!
//! ```text
//! <RFC3339Nano UTC timestamp> <stdout|stderr> <P|F> <content>\n
//! ```
//!
//! The timestamp is when the writer read the bytes. `F` marks a full line,
//! including the unterminated rest of a stream that ended; `P` a piece of a
//! line the writer split at its maximum line length. A reader joins
//! consecutive `P` pieces of one stream up to the next `F`.

use std::time::{Duration, SystemTime};

/// Which of a process's two output streams a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// One parsed line of a process log file, borrowing its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CriLine<'a> {
    pub time: SystemTime,
    pub stream: Stream,
    /// `P`: the content is a piece of a longer line.
    pub partial: bool,
    /// The launch ID carried in the CRI header, if present.
    pub instance: Option<&'a str>,
    /// The bytes the process printed, without the newline.
    pub content: &'a [u8],
}

/// Append one CRI line to `out`. `content` must not contain `\n`.
pub fn format_line(
    out: &mut Vec<u8>,
    time: SystemTime,
    stream: Stream,
    partial: bool,
    content: &[u8],
) {
    format_tagged_line(out, time, stream, partial, content, None);
}

pub(crate) fn format_tagged_line(
    out: &mut Vec<u8>,
    time: SystemTime,
    stream: Stream,
    partial: bool,
    content: &[u8],
    instance: Option<&str>,
) {
    debug_assert!(!content.contains(&b'\n'));
    format_time(out, time);
    out.extend_from_slice(match stream {
        Stream::Stdout => b" stdout ",
        Stream::Stderr => b" stderr ",
    });
    out.push(if partial { b'P' } else { b'F' });
    if let Some(id) = instance {
        out.extend_from_slice(b":encore-instance=");
        out.extend_from_slice(id.as_bytes());
    }
    out.push(b' ');
    out.extend_from_slice(content);
    out.push(b'\n');
}

/// Parse one CRI line, with or without its trailing `\n`. `None` if it is not
/// one, such as a line torn inside its header by a failed write.
///
/// Unrecognized tags are ignored.
pub fn parse_line(line: &[u8]) -> Option<CriLine<'_>> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let mut parts = line.splitn(4, |&b| b == b' ');
    let time = parse_time(parts.next()?)?;
    let stream = match parts.next()? {
        b"stdout" => Stream::Stdout,
        b"stderr" => Stream::Stderr,
        _ => return None,
    };
    let mut tags = parts.next()?.split(|&b| b == b':');
    let partial = match tags.next()? {
        b"P" => true,
        b"F" => false,
        _ => return None,
    };
    let instance = tags.find_map(|tag| {
        let id = std::str::from_utf8(tag.strip_prefix(b"encore-instance=")?).ok()?;
        valid_instance(id).then_some(id)
    });
    let content = parts.next()?;
    Some(CriLine {
        time,
        stream,
        partial,
        instance,
        content,
    })
}

pub(crate) fn valid_instance(id: &str) -> bool {
    id.len() == 32
        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && id.bytes().any(|b| b != b'0')
}

/// RFC 3339 in UTC with nanoseconds, trailing fractional zeros trimmed (Go's
/// `time.RFC3339Nano`). Times before the epoch are written as the epoch.
fn format_time(out: &mut Vec<u8>, time: SystemTime) {
    use std::io::Write;
    let since = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = since.as_secs();
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    let _ = write!(
        out,
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    );
    let nanos = since.subsec_nanos();
    if nanos > 0 {
        let frac = format!("{nanos:09}");
        out.push(b'.');
        out.extend_from_slice(frac.trim_end_matches('0').as_bytes());
    }
    out.push(b'Z');
}

/// Parse an RFC 3339 timestamp: `YYYY-MM-DDTHH:MM:SS`, an optional fraction of
/// up to nine digits, then `Z` or `±HH:MM`.
fn parse_time(s: &[u8]) -> Option<SystemTime> {
    fn num(s: &[u8]) -> Option<i64> {
        if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(s.iter().fold(0, |n, &d| n * 10 + i64::from(d - b'0')))
    }

    if s.len() < 20 || s[4] != b'-' || s[7] != b'-' || s[10] != b'T' {
        return None;
    }
    if s[13] != b':' || s[16] != b':' {
        return None;
    }
    let (year, month, day) = (num(&s[0..4])?, num(&s[5..7])?, num(&s[8..10])?);
    let (hour, min, sec) = (num(&s[11..13])?, num(&s[14..16])?, num(&s[17..19])?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let mut rest = &s[19..];
    let mut nanos = 0u32;
    if let Some(frac) = rest.strip_prefix(b".") {
        let digits = frac.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 || digits > 9 {
            return None;
        }
        nanos = (num(&frac[..digits])? * 10i64.pow(9 - digits as u32)) as u32;
        rest = &frac[digits..];
    }
    let offset = match rest {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let (h, m) = (num(&[*h1, *h2])?, num(&[*m1, *m2])?);
            if h > 23 || m > 59 {
                return None;
            }
            let offset = h * 3600 + m * 60;
            if *sign == b'+' { offset } else { -offset }
        }
        _ => return None,
    };

    let secs = days_from_civil(year, month, day) * 86_400 + hour * 3600 + min * 60 + sec - offset;
    let time = if secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs as u64))?
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))?
    };
    time.checked_add(Duration::from_nanos(u64::from(nanos)))
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The inverse of [`civil_from_days`].
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64, nanos: u32) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::new(secs, nanos)
    }

    fn line(time: SystemTime, stream: Stream, partial: bool, content: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        format_line(&mut out, time, stream, partial, content);
        out
    }

    #[test]
    fn formats_like_kubelet() {
        // 2016-10-06T00:17:09.669794202Z, from the kubelet docs.
        let time = at(1_475_713_029, 669_794_202);
        assert_eq!(
            line(time, Stream::Stdout, false, b"hello"),
            b"2016-10-06T00:17:09.669794202Z stdout F hello\n"
        );
        assert_eq!(
            line(at(1_475_713_029, 500_000_000), Stream::Stderr, true, b""),
            b"2016-10-06T00:17:09.5Z stderr P \n"
        );
        assert_eq!(
            line(at(0, 0), Stream::Stdout, false, b"x"),
            b"1970-01-01T00:00:00Z stdout F x\n"
        );
    }

    #[test]
    fn round_trips() {
        let cases: &[(SystemTime, Stream, bool, &[u8])] = &[
            (
                at(1_475_713_029, 669_794_202),
                Stream::Stdout,
                false,
                b"hello world",
            ),
            (
                at(951_782_400, 1),
                Stream::Stderr,
                true,
                b"leap day  two spaces ",
            ),
            (at(4_102_444_799, 999_999_999), Stream::Stdout, false, b""),
            (
                at(1_700_000_000, 0),
                Stream::Stderr,
                false,
                b"mid\rline \xff bytes",
            ),
        ];
        for &(time, stream, partial, content) in cases {
            let formatted = line(time, stream, partial, content);
            let parsed = parse_line(&formatted).unwrap();
            assert_eq!(
                parsed,
                CriLine {
                    time,
                    stream,
                    partial,
                    instance: None,
                    content
                }
            );
        }
    }

    #[test]
    fn parses_without_newline_and_with_offsets_and_tags() {
        let parsed = parse_line(b"2016-10-06T02:17:09.5+02:00 stdout F:x a b").unwrap();
        assert_eq!(parsed.time, at(1_475_713_029, 500_000_000));
        assert_eq!(parsed.content, b"a b");
        assert!(!parsed.partial);

        let parsed = parse_line(b"2016-10-05T23:17:09-01:00 stderr P \r\n").unwrap();
        assert_eq!(parsed.time, at(1_475_713_029, 0));
        assert_eq!(parsed.content, b"\r");
    }

    #[test]
    fn rejects_invalid_lines() {
        for bad in [
            &b""[..],
            b"\n",
            b"hello",
            b"2016-10-06T00:17:09Z stdout F",
            b"2016-10-06T00:17:09Z stdin F x",
            b"2016-10-06T00:17:09Z stdout X x",
            b"2016-10-06T00:17:09 stdout F x",
            b"2016-13-06T00:17:09Z stdout F x",
            b"2016-10-06T24:17:09Z stdout F x",
            b"2016-10-06T00:17:09.Z stdout F x",
            b"2016-10-06T00:17:09.1234567890Z stdout F x",
            b"2016-10-06 00:17:09Z stdout F x",
            b"2016-10-06T00:17:09+0200 stdout F x",
            b"\x002016-10-06T00:17:09Z stdout F x",
        ] {
            assert_eq!(parse_line(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn civil_dates_round_trip() {
        for days in [-719_468, -1, 0, 1, 11_016, 19_000, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }
}
