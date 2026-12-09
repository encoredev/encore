//! Cron expressions, as a cron job's schedule takes them in every language.
//!
//! The standard five fields — minute, hour, day of month, month, day of week —
//! in the grammar Encore has always accepted (robfig/cron's standard parser):
//! each field a comma-separated list of `*` or `?` (any), a value, or a range
//! `a-b`, each optionally stepped with `/n`. A stepped single value `a/n` runs
//! from `a` to the field's maximum. Months and weekdays may be written by name
//! (`JAN`–`DEC`, `SUN`–`SAT`, any case). Sunday is 0; there is no 7.

/// A field of a cron expression.
struct Field {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [&'static str],
}

const FIELDS: [Field; 5] = [
    Field {
        name: "minute",
        min: 0,
        max: 59,
        names: &[],
    },
    Field {
        name: "hour",
        min: 0,
        max: 23,
        names: &[],
    },
    Field {
        name: "day of month",
        min: 1,
        max: 31,
        names: &[],
    },
    Field {
        name: "month",
        min: 1,
        max: 12,
        names: &[
            "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
        ],
    },
    Field {
        name: "day of week",
        min: 0,
        max: 6,
        names: &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
    },
];

/// Checks `expr` is a valid cron expression; the error is the diagnostic's
/// message.
pub fn check_expression(expr: &str) -> Result<(), String> {
    Expression::parse(expr).map(|_| ())
}

/// A parsed cron expression: the minutes, hours, days, months and weekdays
/// it names, for saying whether a moment is one it runs at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expression {
    /// Each field's values, bit `n` for value `n`.
    fields: [u64; 5],
    /// Whether the day of month field is `*` or `?` unstepped, and so the
    /// day of week field alone says which days (and the other way around).
    any_day_of_month: bool,
    any_day_of_week: bool,
}

impl Expression {
    /// Parses `expr`; the error is the diagnostic's message.
    pub fn parse(expr: &str) -> Result<Self, String> {
        let values: Vec<&str> = expr.split_whitespace().collect();
        if values.len() != FIELDS.len() {
            return Err(
                "invalid cron expression: must have exactly 5 fields (minute, hour, day of \
                 month, month, day of week), e.g. \"* * * * *\""
                    .to_string(),
            );
        }
        let mut fields = [0u64; 5];
        let mut any = [false; 5];
        for (i, (value, field)) in values.iter().zip(&FIELDS).enumerate() {
            (fields[i], any[i]) = parse_field(value, field).map_err(|msg| {
                format!("invalid cron expression: the {} field: {msg}", field.name)
            })?;
        }
        Ok(Self {
            fields,
            any_day_of_month: any[2],
            any_day_of_week: any[4],
        })
    }

    /// Whether the expression runs at the minute `minute` (0–59) of the hour
    /// `hour` (0–23), on day `day` (1–31) of month `month` (1–12), a
    /// `weekday` (0–6, Sunday 0).
    ///
    /// As cron has it, a day is one the expression runs on if it is one of
    /// both day fields, or of either when neither is `*`: `0 0 1 * MON` is
    /// midnight on the 1st and on every Monday.
    pub fn matches(&self, minute: u32, hour: u32, day: u32, month: u32, weekday: u32) -> bool {
        let has = |field: usize, value: u32| value < 64 && self.fields[field] & (1 << value) != 0;
        let day_of_month = has(2, day);
        let day_of_week = has(4, weekday);
        let day_matches = match self.any_day_of_month || self.any_day_of_week {
            true => day_of_month && day_of_week,
            false => day_of_month || day_of_week,
        };
        has(0, minute) && has(1, hour) && has(3, month) && day_matches
    }
}

/// A field's values as a bit set, and whether it is any value: `*` or `?`,
/// unstepped.
fn parse_field(value: &str, field: &Field) -> Result<(u64, bool), String> {
    let mut bits = 0u64;
    let mut any = false;
    for term in value.split(',') {
        if term.is_empty() {
            return Err(format!("{value:?} has an empty item"));
        }
        let (range, step) = match term.split_once('/') {
            Some((range, step)) => (range, Some(step)),
            None => (term, None),
        };
        let step = match step {
            Some(step) => match step.parse::<u32>() {
                Ok(0) => return Err(format!("{term:?} steps by 0")),
                Ok(step) => Some(step),
                Err(_) => return Err(format!("{term:?} has no valid step after \"/\"")),
            },
            None => None,
        };
        let (start, end) = if range == "*" || range == "?" {
            any |= step.is_none_or(|step| step == 1);
            (field.min, field.max)
        } else {
            match range.split_once('-') {
                Some((start, end)) => (value_of(start, field)?, value_of(end, field)?),
                None => {
                    let start = value_of(range, field)?;
                    // `a/n` runs from a to the end.
                    (start, if step.is_some() { field.max } else { start })
                }
            }
        };
        if start > end {
            return Err(format!("range {term:?} has a start greater than its end"));
        }
        for n in (start..=end).step_by(step.unwrap_or(1) as usize) {
            bits |= 1 << n;
        }
    }
    Ok((bits, any))
}

/// A field's value written as a number or a name.
fn value_of(s: &str, field: &Field) -> Result<u32, String> {
    let lower = s.to_ascii_lowercase();
    let n = match field.names.iter().position(|name| *name == lower) {
        Some(i) => i as u32 + field.min,
        None => s
            .parse::<u32>()
            .map_err(|_| format!("{s:?} is not a {}", field.name))?,
    };
    if n < field.min || n > field.max {
        return Err(format!("{n} is outside {}–{}", field.min, field.max));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::{Expression, check_expression};

    #[test]
    fn accepts_the_standard_grammar() {
        for expr in [
            "* * * * *",
            "0 0 * * *",
            "*/15 * * * *",
            "0 9-17 * * 1-5",
            "0,30 * * * *",
            "5/10 * * * *",
            "0 0 1 jan,JUL *",
            "0 0 ? * MON-fri",
            "59 23 31 12 6",
            "0 0 1-31/2 * *",
        ] {
            assert_eq!(check_expression(expr), Ok(()), "{expr}");
        }
    }

    #[test]
    fn rejects_what_is_not_a_schedule() {
        for (expr, want) in [
            ("* * * *", "exactly 5 fields"),
            ("* * * * * *", "exactly 5 fields"),
            ("60 * * * *", "the minute field: 60 is outside 0–59"),
            ("* 24 * * *", "the hour field: 24 is outside 0–23"),
            ("* * 0 * *", "the day of month field: 0 is outside 1–31"),
            ("* * * 13 *", "the month field: 13 is outside 1–12"),
            ("* * * * 7", "the day of week field: 7 is outside 0–6"),
            ("*/0 * * * *", "steps by 0"),
            ("*/x * * * *", "no valid step"),
            ("10-5 * * * *", "has a start greater than its end"),
            ("1,,2 * * * *", "an empty item"),
            ("a * * * *", "\"a\" is not a minute"),
            ("* * * foo *", "\"foo\" is not a month"),
            ("@daily * * * *", "is not a minute"),
            ("1-2-3 * * * *", "is not a minute"),
        ] {
            let err = check_expression(expr).expect_err(expr);
            assert!(err.contains(want), "{expr}: {err}");
        }
    }

    #[test]
    fn says_which_moments_it_runs_at() {
        let at = |expr: &str, (minute, hour, day, month, weekday)| {
            Expression::parse(expr)
                .unwrap()
                .matches(minute, hour, day, month, weekday)
        };
        // Sunday 1 March, 04:00.
        let sunday = (0, 4, 1, 3, 0);
        assert!(at("* * * * *", sunday));
        assert!(at("0 4 * * *", sunday));
        assert!(!at("1 4 * * *", sunday));
        assert!(at("*/15 * * * *", (45, 4, 1, 3, 0)));
        assert!(!at("*/15 * * * *", (50, 4, 1, 3, 0)));
        assert!(at("5/10 * * * *", (25, 4, 1, 3, 0)));
        assert!(!at("5/10 * * * *", (20, 4, 1, 3, 0)));
        assert!(at("0 9-17 * * 1-5", (0, 9, 2, 3, 1)));
        assert!(!at("0 9-17 * * 1-5", (0, 9, 1, 3, 0)));
        assert!(at("0 0 1 jan,JUL *", (0, 0, 1, 7, 3)));
        assert!(!at("0 0 1 jan,JUL *", (0, 0, 1, 8, 3)));
        // Both day fields restricted: either will do.
        assert!(at("0 4 15 * SUN", sunday));
        assert!(at("0 4 1 * MON", sunday));
        assert!(!at("0 4 15 * MON", sunday));
        // One of them any: both must.
        assert!(!at("0 4 15 * *", sunday));
        assert!(!at("0 4 * * MON", sunday));
        assert!(at("0 4 ? * SUN", sunday));
        // A stepped `*` is not any.
        assert!(at("0 4 */2 * MON", sunday));
        assert!(!at("0 4 */2 * MON", (0, 4, 2, 3, 2)));
    }
}
