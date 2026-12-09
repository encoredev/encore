//! Timestamp formatting. Records carry milliseconds since the Unix epoch; the
//! wire spells them as RFC 3339 in local time with its offset, and people
//! read them as local wall-clock time.

use chrono::{DateTime, FixedOffset, Local, Offset, SecondsFormat, Utc};

/// Formats timestamps as wall-clock time in one fixed UTC offset.
///
/// The offset is read once rather than per timestamp: a run that crosses a
/// daylight-saving change keeps the offset it started with, which is the lesser
/// evil next to every line paying for a timezone lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeFmt {
    offset_secs: i64,
    /// Whether a [stamp](Self::stamp) has the date and offset.
    dated: bool,
}

impl TimeFmt {
    /// The machine's local time.
    pub fn local() -> Self {
        Self {
            offset_secs: Local::now().offset().fix().local_minus_utc() as i64,
            dated: false,
        }
    }

    /// UTC, which is what tests use so their output doesn't depend on where
    /// they run.
    pub fn utc() -> Self {
        Self {
            offset_secs: 0,
            dated: false,
        }
    }

    /// Stamps with the date and offset: RFC 3339.
    pub fn dated(self) -> Self {
        Self {
            dated: true,
            ..self
        }
    }

    /// A line's timestamp: [`hms_millis`](Self::hms_millis), or dated RFC 3339
    /// in the offset.
    pub fn stamp(&self, ts_ms: u64) -> String {
        match self.dated {
            true => rfc3339_in(
                ts_ms,
                FixedOffset::east_opt(self.offset_secs as i32).unwrap_or(Utc.fix()),
            ),
            false => self.hms_millis(ts_ms),
        }
    }

    /// How wide a [stamp](Self::stamp) is.
    pub fn stamp_width(&self) -> usize {
        match self.dated {
            true => "2026-09-30T12:04:31.204+00:00".len(),
            false => "12:04:31.204".len(),
        }
    }

    /// `HH:MM:SS.mmm`.
    pub fn hms_millis(&self, ts_ms: u64) -> String {
        let (h, m, s) = self.hms_parts(ts_ms);
        format!("{h:02}:{m:02}:{s:02}.{:03}", ts_ms % 1000)
    }

    /// `HH:MM:SS`.
    pub fn hms(&self, ts_ms: u64) -> String {
        let (h, m, s) = self.hms_parts(ts_ms);
        format!("{h:02}:{m:02}:{s:02}")
    }

    fn hms_parts(&self, ts_ms: u64) -> (i64, i64, i64) {
        let secs = (ts_ms / 1000) as i64 + self.offset_secs;
        let day = secs.rem_euclid(86_400);
        (day / 3600, (day / 60) % 60, day % 60)
    }
}

/// Spells a millisecond timestamp as RFC 3339 in local time, with the offset
/// local time had then (`2026-09-30T14:04:31.204+02:00`).
pub fn to_rfc3339(ts_ms: u64) -> String {
    let at = DateTime::<Utc>::from_timestamp_millis(ts_ms as i64).unwrap_or_default();
    rfc3339_in(ts_ms, at.with_timezone(&Local).offset().fix())
}

/// Spells a millisecond timestamp as RFC 3339 in `offset`, to the
/// millisecond.
pub fn rfc3339_in(ts_ms: u64, offset: FixedOffset) -> String {
    DateTime::<Utc>::from_timestamp_millis(ts_ms as i64)
        .unwrap_or_default()
        .with_timezone(&offset)
        .to_rfc3339_opts(SecondsFormat::Millis, false)
}

/// Reads an RFC 3339 timestamp back into milliseconds since the epoch.
pub fn from_rfc3339(s: &str) -> Option<u64> {
    let dt = DateTime::parse_from_rfc3339(s).ok()?;
    u64::try_from(dt.timestamp_millis()).ok()
}

/// A duration the way a person would say it: `4ms`, `142ms`, `1.24s`, `3m 30s`.
pub fn human_ms(ms: u64) -> String {
    match ms {
        0..=999 => format!("{ms}ms"),
        1000..=9_999 => format!("{:.2}s", ms as f64 / 1000.0),
        10_000..=59_999 => format!("{:.1}s", ms as f64 / 1000.0),
        _ => {
            let secs = ms / 1000;
            match (secs / 3600, (secs / 60) % 60, secs % 60) {
                (0, m, 0) => format!("{m}m"),
                (0, m, s) => format!("{m}m {s}s"),
                (h, 0, _) => format!("{h}h"),
                (h, m, _) => format!("{h}h {m}m"),
            }
        }
    }
}

/// The serde representation of a record timestamp.
pub mod rfc3339 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(ts_ms: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::to_rfc3339(*ts_ms))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        let s = String::deserialize(d)?;
        super::from_rfc3339(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid timestamp {s:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-09-30T12:04:31.204Z
    const TS: u64 = 1_790_769_871_204;

    #[test]
    fn timestamps_are_local_with_their_offset() {
        let local = DateTime::<Utc>::from_timestamp_millis(TS as i64)
            .unwrap()
            .with_timezone(&Local);
        assert_eq!(
            to_rfc3339(TS),
            local.to_rfc3339_opts(SecondsFormat::Millis, false)
        );
        let east = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(rfc3339_in(TS, east), "2026-09-30T14:04:31.204+02:00");
        let utc = FixedOffset::east_opt(0).unwrap();
        assert_eq!(rfc3339_in(TS, utc), "2026-09-30T12:04:31.204+00:00");
    }

    #[test]
    fn a_dated_stamp_is_rfc3339() {
        assert_eq!(TimeFmt::utc().stamp(TS), "12:04:31.204");
        let dated = TimeFmt::utc().dated();
        assert_eq!(dated.stamp(TS), "2026-09-30T12:04:31.204+00:00");
        assert_eq!(dated.stamp_width(), dated.stamp(TS).len());
        assert_eq!(TimeFmt::utc().stamp_width(), 12);
    }

    #[test]
    fn timestamps_round_trip_through_rfc3339() {
        assert_eq!(from_rfc3339(&to_rfc3339(TS)), Some(TS));
        assert_eq!(from_rfc3339("2026-09-30T12:04:31.204Z"), Some(TS));
        // Another offset names the same instant.
        assert_eq!(from_rfc3339("2026-09-30T14:04:31.204+02:00"), Some(TS));
        assert_eq!(from_rfc3339("yesterday"), None);
    }

    #[test]
    fn wall_clock_time_follows_the_offset() {
        assert_eq!(TimeFmt::utc().hms_millis(TS), "12:04:31.204");
        assert_eq!(TimeFmt::utc().hms(TS), "12:04:31");
        let west = TimeFmt {
            offset_secs: -13 * 3600,
            dated: false,
        };
        assert_eq!(west.hms(TS), "23:04:31");
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(human_ms(4), "4ms");
        assert_eq!(human_ms(1240), "1.24s");
        assert_eq!(human_ms(12_300), "12.3s");
        assert_eq!(human_ms(210_000), "3m 30s");
        assert_eq!(human_ms(120_000), "2m");
        assert_eq!(human_ms(3_600_000), "1h");
    }
}
