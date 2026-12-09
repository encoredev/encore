//! Byte-range header parsing: `Content-Range` for resumable uploads (port of
//! `range.go`), and the `Range` *request* header for ranged downloads.

/// A parsed `Content-Range`. Any of the values is `-1` when the corresponding
/// part of the header was `*` (unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub lo: i64,
    pub hi: i64,
    pub sz: i64,
}

/// Parses a `Content-Range` of the form `bytes {lo}-{hi}/{total}`, where the
/// range or the total may be `*`. Returns `None` on a malformed header.
pub fn parse_byte_range(input: &str) -> Option<ByteRange> {
    let rest = input.strip_prefix("bytes ")?;
    let (range, total) = {
        let mut parts = rest.splitn(2, '/');
        let a = parts.next()?;
        let b = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        (a, b)
    };

    let mut ret = ByteRange {
        lo: -1,
        hi: -1,
        sz: -1,
    };

    if range != "*" {
        let mut nums = range.splitn(2, '-');
        let lo = nums.next()?;
        let hi = nums.next()?;
        if nums.next().is_some() {
            return None;
        }
        ret.lo = lo.parse().ok()?;
        ret.hi = hi.parse().ok()?;
    }

    if total != "*" {
        ret.sz = total.parse().ok()?;
    }

    Some(ret)
}

/// A single-range `Range` request header (RFC 9110 §14.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeSpec {
    /// `bytes={first}-{last}`, inclusive on both ends.
    FromTo { first: u64, last: u64 },
    /// `bytes={first}-`: from `first` to the end.
    From { first: u64 },
    /// `bytes=-{len}`: the final `len` bytes.
    Suffix { len: u64 },
}

impl RangeSpec {
    /// Resolves this spec against a representation of `size` bytes, returning
    /// the inclusive `[lo, hi]` indices to serve. `None` means the range is
    /// unsatisfiable and the caller should answer 416.
    pub fn resolve(&self, size: u64) -> Option<(u64, u64)> {
        match *self {
            RangeSpec::FromTo { first, last } => {
                if first >= size {
                    return None;
                }
                Some((first, last.min(size - 1)))
            }
            RangeSpec::From { first } => {
                if first >= size {
                    return None;
                }
                Some((first, size - 1))
            }
            RangeSpec::Suffix { len } => {
                if len == 0 || size == 0 {
                    return None;
                }
                Some((size - len.min(size), size - 1))
            }
        }
    }
}

/// Parses a `Range` request header of the form `bytes={first}-{last}`,
/// `bytes={first}-` or `bytes=-{len}`.
///
/// Returns `None` for anything else — including multi-range requests, which are
/// legal HTTP but unsupported here. Callers treat `None` as "no range", i.e.
/// serve the whole representation, which is always a valid response.
pub fn parse_range_header(input: &str) -> Option<RangeSpec> {
    let (unit, spec) = input.trim().split_once('=')?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return None;
    }

    let spec = spec.trim();
    if spec.contains(',') {
        return None;
    }

    let (first, last) = spec.split_once('-')?;
    let (first, last) = (first.trim(), last.trim());

    match (first.is_empty(), last.is_empty()) {
        (true, true) => None,
        (true, false) => Some(RangeSpec::Suffix {
            len: last.parse().ok()?,
        }),
        (false, true) => Some(RangeSpec::From {
            first: first.parse().ok()?,
        }),
        (false, false) => {
            let first: u64 = first.parse().ok()?;
            let last: u64 = last.parse().ok()?;
            if last < first {
                return None;
            }
            Some(RangeSpec::FromTo { first, last })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges() {
        assert_eq!(
            parse_byte_range("bytes 0-1023/10000"),
            Some(ByteRange {
                lo: 0,
                hi: 1023,
                sz: 10000
            })
        );
        assert_eq!(
            parse_byte_range("bytes */10000"),
            Some(ByteRange {
                lo: -1,
                hi: -1,
                sz: 10000
            })
        );
        assert_eq!(
            parse_byte_range("bytes 0-1023/*"),
            Some(ByteRange {
                lo: 0,
                hi: 1023,
                sz: -1
            })
        );
        assert_eq!(parse_byte_range("garbage"), None);
        assert_eq!(parse_byte_range("bytes 0-1023"), None);
        assert_eq!(parse_byte_range("bytes 0/10"), None);
    }

    #[test]
    fn parses_range_request_headers() {
        assert_eq!(
            parse_range_header("bytes=0-99"),
            Some(RangeSpec::FromTo { first: 0, last: 99 })
        );
        assert_eq!(
            parse_range_header("bytes=100-"),
            Some(RangeSpec::From { first: 100 })
        );
        assert_eq!(
            parse_range_header("bytes=-50"),
            Some(RangeSpec::Suffix { len: 50 })
        );
        // A single byte.
        assert_eq!(
            parse_range_header("bytes=7-7"),
            Some(RangeSpec::FromTo { first: 7, last: 7 })
        );
        // Tolerate incidental whitespace and unit casing.
        assert_eq!(
            parse_range_header(" Bytes = 5-9 "),
            Some(RangeSpec::FromTo { first: 5, last: 9 })
        );
    }

    #[test]
    fn rejects_unsupported_and_malformed_range_headers() {
        // Multi-range: legal HTTP, unsupported here.
        assert_eq!(parse_range_header("bytes=0-9,20-29"), None);
        assert_eq!(parse_range_header("items=0-9"), None);
        assert_eq!(parse_range_header("bytes=-"), None);
        assert_eq!(parse_range_header("bytes=abc-9"), None);
        assert_eq!(parse_range_header("bytes=9-abc"), None);
        // Backwards range.
        assert_eq!(parse_range_header("bytes=9-4"), None);
        assert_eq!(parse_range_header("bytes=0"), None);
        assert_eq!(parse_range_header("0-9"), None);
        assert_eq!(parse_range_header(""), None);
    }

    #[test]
    fn resolves_ranges_against_a_size() {
        let size = 10;
        assert_eq!(
            RangeSpec::FromTo { first: 0, last: 4 }.resolve(size),
            Some((0, 4))
        );
        // A `last` past the end is clamped, not rejected.
        assert_eq!(
            RangeSpec::FromTo { first: 5, last: 99 }.resolve(size),
            Some((5, 9))
        );
        assert_eq!(RangeSpec::From { first: 3 }.resolve(size), Some((3, 9)));
        assert_eq!(RangeSpec::Suffix { len: 4 }.resolve(size), Some((6, 9)));
        // A suffix longer than the object yields the whole object.
        assert_eq!(RangeSpec::Suffix { len: 99 }.resolve(size), Some((0, 9)));
    }

    #[test]
    fn reports_unsatisfiable_ranges() {
        let size = 10;
        assert_eq!(
            RangeSpec::FromTo {
                first: 10,
                last: 20
            }
            .resolve(size),
            None
        );
        assert_eq!(RangeSpec::From { first: 10 }.resolve(size), None);
        assert_eq!(RangeSpec::Suffix { len: 0 }.resolve(size), None);
        // Nothing is satisfiable against an empty object.
        assert_eq!(RangeSpec::FromTo { first: 0, last: 0 }.resolve(0), None);
        assert_eq!(RangeSpec::From { first: 0 }.resolve(0), None);
        assert_eq!(RangeSpec::Suffix { len: 1 }.resolve(0), None);
    }
}
