use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fmt::{Debug, Display},
    hash::{Hash, Hasher},
    ops::{Add, Div, Mul, Neg, Sub},
    str::FromStr,
};

use bytes::BytesMut;
use malachite::base::num::arithmetic::traits::{Pow, Sign, UnsignedAbs};
use malachite::base::num::conversion::traits::RoundingFrom;
use malachite::base::num::logic::traits::SignificantBits;
use malachite::base::rounding_modes::RoundingMode;
use malachite::rational::Rational;
use malachite::rational::conversion::{primitive_float_from_rational, primitive_int_from_rational};
use malachite::{Integer, Natural};
use serde::{Serialize, Serializer};

use crate::postgres;

/// Represents any valid value in a request/response payload.
///
/// It is a more type-safe version of JSON, where we support additional
/// semantic types like timestamps.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum PValue {
    /// Represents a JSON null value.
    Null,

    /// Represents a JSON boolean.
    Bool(bool),

    /// Represents a JSON number, whether integer or floating point.
    Number(serde_json::Number),

    /// Represents a Decimal type with arbitrary precision.
    Decimal(Decimal),

    /// Represents a JSON string.
    String(String),

    /// Represents a JSON array.
    Array(Vec<PValue>),

    /// Represents a JSON object.
    Object(PValues),

    // Represents a datetime value.
    DateTime(DateTime),
}

impl PValue {
    pub fn is_null(&self) -> bool {
        matches!(self, PValue::Null)
    }

    pub fn is_array(&self) -> bool {
        matches!(self, PValue::Array(..))
    }

    /// If the `PValue` is a String, returns the associated str.
    /// Returns None otherwise.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            PValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            PValue::Null => "null",
            PValue::Bool(_) => "boolean",
            PValue::Number(_) => "number",
            PValue::String(_) => "string",
            PValue::Array(_) => "array",
            PValue::Object(_) => "object",
            PValue::DateTime(_) => "datetime",
            PValue::Decimal(_) => "decimal",
        }
    }
}

pub type PValues = BTreeMap<String, PValue>;

pub type DateTime = chrono::DateTime<chrono::FixedOffset>;

/// An arbitrary-precision decimal number with the semantics of Postgres's
/// `NUMERIC`: an exact value with a display scale, NaN, or ±Infinity.
///
/// The scale is the fewest digits shown after the decimal point. Parsing
/// `7.00`, or decoding it from a `NUMERIC(10,2)` column, gives scale 2, so it
/// displays as `7.00` rather than `7`. A value with more digits than its
/// scale, such as a quotient, shows all of them if its decimal expansion
/// terminates, and is rounded (half to even) to at least ten digits if it
/// doesn't: `1/3` displays as `0.3333333333`. Display never uses an exponent.
///
/// Equality, hashing and ordering compare values and ignore the scale, as
/// Postgres and Python's `decimal` do: `7.00 == 7.0`. As in Postgres (and
/// unlike IEEE floats), NaN equals NaN and sorts above every other value, so
/// the order is total: `-Infinity < finite values < Infinity < NaN`.
///
/// Arithmetic is exact and takes the result's scale from Python's `decimal`:
/// the larger scale for addition and subtraction, their sum for
/// multiplication, and the dividend's minus the divisor's for division. An
/// operation without a defined result gives NaN (`Infinity - Infinity`,
/// `0 * Infinity`, `0 / 0`), and dividing a nonzero value by zero gives an
/// infinity, as with IEEE floats.
#[derive(Clone, Debug)]
pub struct Decimal(Repr);

#[derive(Clone, Debug)]
enum Repr {
    Finite { value: Rational, scale: u64 },
    NegInfinity,
    Infinity,
    NaN,
}

/// The fewest digits after the decimal point a value whose decimal expansion
/// doesn't terminate, such as `1/3`, is displayed with.
const MIN_INEXACT_SCALE: u64 = 10;

/// The largest exponent magnitude [`Decimal::from_str`] accepts. Postgres's
/// `NUMERIC` holds at most 131072 digits before the decimal point (and 16383
/// after), so larger exponents can't be stored anyway, and bounding them
/// bounds the work parsing a short string can cause.
const MAX_EXPONENT: u64 = 131_072;

impl Decimal {
    fn finite(value: Rational, scale: u64) -> Self {
        Decimal(Repr::Finite { value, scale })
    }

    /// The fewest digits shown after the decimal point, or `None` for NaN and
    /// the infinities.
    pub fn scale(&self) -> Option<u64> {
        match &self.0 {
            Repr::Finite { scale, .. } => Some(*scale),
            _ => None,
        }
    }

    /// The sign of the value; NaN has none and gives `Equal`.
    fn sign(&self) -> Ordering {
        match &self.0 {
            Repr::Finite { value, .. } => value.sign(),
            Repr::NegInfinity => Ordering::Less,
            Repr::Infinity => Ordering::Greater,
            Repr::NaN => Ordering::Equal,
        }
    }

    /// The infinity with the sign `sign`.
    fn infinity(sign: Ordering) -> Self {
        Decimal(if sign == Ordering::Less {
            Repr::NegInfinity
        } else {
            Repr::Infinity
        })
    }

    /// The position of the value's kind in the order, for comparing values of
    /// different kinds.
    fn rank(&self) -> u8 {
        match &self.0 {
            Repr::NegInfinity => 0,
            Repr::Finite { .. } => 1,
            Repr::Infinity => 2,
            Repr::NaN => 3,
        }
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Decimal {}

impl Hash for Decimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.rank().hash(state);
        if let Repr::Finite { value, .. } = &self.0 {
            value.hash(state);
        }
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        match (&self.0, &other.0) {
            (Repr::Finite { value: a, .. }, Repr::Finite { value: b, .. }) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Neg for &Decimal {
    type Output = Decimal;

    fn neg(self) -> Self::Output {
        match &self.0 {
            Repr::Finite { value, scale } => Decimal::finite(-value, *scale),
            Repr::NegInfinity => Decimal(Repr::Infinity),
            Repr::Infinity => Decimal(Repr::NegInfinity),
            Repr::NaN => Decimal(Repr::NaN),
        }
    }
}

impl Add for &Decimal {
    type Output = Decimal;

    fn add(self, rhs: Self) -> Self::Output {
        use Repr::*;
        match (&self.0, &rhs.0) {
            (
                Finite {
                    value: a,
                    scale: sa,
                },
                Finite {
                    value: b,
                    scale: sb,
                },
            ) => Decimal::finite(a + b, (*sa).max(*sb)),
            (NaN, _) | (_, NaN) | (Infinity, NegInfinity) | (NegInfinity, Infinity) => Decimal(NaN),
            (Infinity, _) | (_, Infinity) => Decimal(Infinity),
            (NegInfinity, _) | (_, NegInfinity) => Decimal(NegInfinity),
        }
    }
}

impl Sub for &Decimal {
    type Output = Decimal;

    fn sub(self, rhs: Self) -> Self::Output {
        self + &-rhs
    }
}

impl Mul for &Decimal {
    type Output = Decimal;

    fn mul(self, rhs: Self) -> Self::Output {
        use Repr::*;
        match (&self.0, &rhs.0) {
            (
                Finite {
                    value: a,
                    scale: sa,
                },
                Finite {
                    value: b,
                    scale: sb,
                },
            ) => Decimal::finite(a * b, sa.saturating_add(*sb)),
            (NaN, _) | (_, NaN) => Decimal(NaN),
            // At least one infinity.
            _ => match (self.sign(), rhs.sign()) {
                (Ordering::Equal, _) | (_, Ordering::Equal) => Decimal(NaN),
                (a, b) => Decimal::infinity(if a == b {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }),
            },
        }
    }
}

impl Div for &Decimal {
    type Output = Decimal;

    fn div(self, rhs: Self) -> Self::Output {
        use Repr::*;
        match (&self.0, &rhs.0) {
            (NaN, _) | (_, NaN) => Decimal(NaN),
            (Infinity | NegInfinity, Infinity | NegInfinity) => Decimal(NaN),
            (Infinity | NegInfinity, Finite { value, .. }) => match value.sign() {
                Ordering::Equal => self.clone(),
                sign if sign == self.sign() => Decimal(Infinity),
                _ => Decimal(NegInfinity),
            },
            (Finite { scale, .. }, Infinity | NegInfinity) => {
                Decimal::finite(Rational::from(0u32), *scale)
            }
            (
                Finite {
                    value: a,
                    scale: sa,
                },
                Finite {
                    value: b,
                    scale: sb,
                },
            ) => {
                if b.sign() == Ordering::Equal {
                    match a.sign() {
                        Ordering::Equal => Decimal(NaN),
                        sign => Decimal::infinity(sign),
                    }
                } else {
                    Decimal::finite(a / b, sa.saturating_sub(*sb))
                }
            }
        }
    }
}

macro_rules! int_from_decimal {
    ($($int:ty),*) => {$(
        impl TryFrom<&Decimal> for $int {
            type Error = primitive_int_from_rational::SignedFromRationalError;

            fn try_from(value: &Decimal) -> Result<Self, Self::Error> {
                match &value.0 {
                    Repr::Finite { value, .. } => <$int>::try_from(value),
                    _ => Err(primitive_int_from_rational::SignedFromRationalError),
                }
            }
        }
    )*};
}

int_from_decimal!(i64, i32, i16);

macro_rules! float_from_decimal {
    ($($float:ident),*) => {$(
        impl TryFrom<&Decimal> for $float {
            type Error = primitive_float_from_rational::FloatConversionError;

            fn try_from(value: &Decimal) -> Result<Self, Self::Error> {
                match &value.0 {
                    Repr::Finite { value, .. } => $float::try_from(value),
                    Repr::NegInfinity => Ok($float::NEG_INFINITY),
                    Repr::Infinity => Ok($float::INFINITY),
                    Repr::NaN => Ok($float::NAN),
                }
            }
        }
    )*};
}

float_from_decimal!(f64, f32);

/// Compares as IEEE floats do: NaN equals nothing.
impl PartialEq<f64> for &Decimal {
    fn eq(&self, other: &f64) -> bool {
        self.partial_cmp(other) == Some(Ordering::Equal)
    }
}

/// Compares as IEEE floats do: NaN is unordered.
impl PartialOrd<f64> for &Decimal {
    fn partial_cmp(&self, other: &f64) -> Option<Ordering> {
        match &self.0 {
            Repr::Finite { value, .. } => value.partial_cmp(other),
            Repr::NegInfinity => f64::NEG_INFINITY.partial_cmp(other),
            Repr::Infinity => f64::INFINITY.partial_cmp(other),
            Repr::NaN => None,
        }
    }
}

/// Parses Postgres's `NUMERIC` input syntax, which is also what Python's
/// `str(Decimal)` and JavaScript's `String(number)` produce: an optionally
/// signed decimal with an optional exponent (`-1.50`, `.5`, `1.5e-3`), or
/// `NaN`, `Infinity`, `Inf` in any case, the infinities optionally signed.
/// The scale is the number of digits after the decimal point the written
/// value has: 2 for `7.00` and `0.07e0`, 1 for `1.50e1`, 0 for `15e1`.
impl FromStr for Decimal {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_decimal(s).ok_or_else(|| anyhow::anyhow!("Failed to parse decimal from string: {s}"))
    }
}

fn parse_decimal(s: &str) -> Option<Decimal> {
    let (negative, unsigned) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if unsigned.eq_ignore_ascii_case("nan") {
        return Some(Decimal(Repr::NaN));
    }
    if unsigned.eq_ignore_ascii_case("infinity") || unsigned.eq_ignore_ascii_case("inf") {
        return Some(Decimal::infinity(if negative {
            Ordering::Less
        } else {
            Ordering::Greater
        }));
    }

    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(i) => (&unsigned[..i], parse_exponent(&unsigned[i + 1..])?),
        None => (unsigned, 0),
    };
    let (int_digits, frac_digits) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int_digits.is_empty() && frac_digits.is_empty()
        || !(int_digits.bytes().chain(frac_digits.bytes())).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits = Integer::from_str(&[int_digits, frac_digits].concat()).ok()?;

    // The value is `digits × 10^shift`.
    let shift = exponent - frac_digits.len() as i64;
    let mut value = Rational::from(digits);
    let power = Rational::from(Natural::from(10u32).pow(shift.unsigned_abs()));
    if shift >= 0 {
        value *= power;
    } else {
        value /= power;
    }
    if negative {
        value = -value;
    }
    Some(Decimal::finite(value, (-shift).max(0) as u64))
}

fn parse_exponent(s: &str) -> Option<i64> {
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let magnitude = digits.parse::<u64>().ok().filter(|&m| m <= MAX_EXPONENT)? as i64;
    Some(if negative { -magnitude } else { magnitude })
}

/// The number of digits after the decimal point in `value`'s decimal
/// expansion, or `None` if it doesn't terminate: if its denominator has a
/// prime factor other than 2 and 5.
fn exact_scale(value: &Rational) -> Option<u64> {
    let denominator = value.denominator_ref();
    let twos = denominator.trailing_zeros().unwrap_or(0);
    let odd = denominator >> twos;
    // `odd` must be 5^fives, which has between fives·log2(5) and
    // fives·log2(5) + 1 significant bits.
    let estimate = (odd.significant_bits() as f64 / 5f64.log2()) as u64;
    let fives = (estimate.saturating_sub(1)..=estimate + 1)
        .find(|&fives| Natural::from(5u32).pow(fives) == odd)?;
    Some(twos.max(fives))
}

impl Display for Decimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (value, scale) = match &self.0 {
            Repr::Finite { value, scale } => (value, *scale),
            Repr::NegInfinity => return f.write_str("-Infinity"),
            Repr::Infinity => return f.write_str("Infinity"),
            Repr::NaN => return f.write_str("NaN"),
        };
        let scale = match exact_scale(value) {
            Some(exact) => exact.max(scale),
            None => scale.max(MIN_INEXACT_SCALE),
        };
        let shifted = value * Rational::from(Natural::from(10u32).pow(scale));
        let (units, _) = Integer::rounding_from(shifted, RoundingMode::Nearest);
        if units < 0u32 {
            f.write_str("-")?;
        }
        let digits = units.unsigned_abs().to_string();
        let scale = scale as usize;
        if digits.len() > scale {
            let (int_part, frac_part) = digits.split_at(digits.len() - scale);
            f.write_str(int_part)?;
            if scale > 0 {
                write!(f, ".{frac_part}")?;
            }
            Ok(())
        } else {
            write!(f, "0.{}{digits}", "0".repeat(scale - digits.len()))
        }
    }
}

impl From<Rational> for Decimal {
    fn from(r: Rational) -> Self {
        Decimal::finite(r, 0)
    }
}

impl tokio_postgres::types::ToSql for Decimal {
    fn to_sql(
        &self,
        _ty: &tokio_postgres::types::Type,
        out: &mut BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        let n = postgres::numeric::Numeric::from_str(&self.to_string())?;
        postgres::numeric::numeric_to_sql(n, out);
        Ok(tokio_postgres::types::IsNull::No)
    }

    tokio_postgres::types::accepts!(NUMERIC);
    tokio_postgres::types::to_sql_checked!();
}

impl<'a> tokio_postgres::types::FromSql<'a> for Decimal {
    fn from_sql(
        _ty: &tokio_postgres::types::Type,
        raw: &[u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        // `Numeric` displays with exactly its scale's digits after the decimal
        // point (`7.00`), and as `NaN`/`Infinity`/`-Infinity`, all of which
        // parse back with the same scale.
        let n = postgres::numeric::numeric_from_sql(raw)?;
        let d = Decimal::from_str(&n.to_string())?;
        Ok(d)
    }

    tokio_postgres::types::accepts!(NUMERIC);
}

impl Serialize for PValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            PValue::Null => serializer.serialize_unit(),
            PValue::Bool(b) => serializer.serialize_bool(*b),
            PValue::Number(n) => n.serialize(serializer),
            PValue::String(s) => serializer.serialize_str(s),
            PValue::Array(a) => a.serialize(serializer),
            PValue::Object(o) => o.serialize(serializer),
            PValue::DateTime(dt) => dt.serialize(serializer),
            PValue::Decimal(d) => serializer.serialize_str(&d.to_string()),
        }
    }
}

impl Display for PValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PValue::Null => write!(f, "null"),
            PValue::Bool(b) => write!(f, "{b}"),
            PValue::Number(n) => write!(f, "{n}"),
            PValue::String(s) => write!(f, "{s}"),
            PValue::DateTime(dt) => write!(f, "{}", dt.to_rfc3339()),
            PValue::Array(a) => {
                write!(f, "[")?;
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, "]")
            }
            PValue::Object(o) => {
                write!(f, "{{")?;
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            PValue::Decimal(d) => write!(f, "{d}",),
        }
    }
}

impl From<serde_json::Value> for PValue {
    fn from(value: serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => PValue::Null,
            serde_json::Value::Bool(b) => PValue::Bool(b),
            serde_json::Value::Number(n) => PValue::Number(n),
            serde_json::Value::String(s) => PValue::String(s),
            serde_json::Value::Array(a) => PValue::Array(a.into_iter().map(PValue::from).collect()),
            serde_json::Value::Object(o) => {
                PValue::Object(o.into_iter().map(|(k, v)| (k, PValue::from(v))).collect())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;

    use tokio_postgres::types::{FromSql, ToSql, Type};

    use super::*;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    fn hash(d: &Decimal) -> u64 {
        let mut h = DefaultHasher::new();
        d.hash(&mut h);
        h.finish()
    }

    /// Encodes `s` as Postgres's binary NUMERIC and decodes it as a `Decimal`.
    fn through_postgres(s: &str) -> Decimal {
        let mut buf = BytesMut::new();
        postgres::numeric::numeric_to_sql(
            postgres::numeric::Numeric::from_str(s).unwrap(),
            &mut buf,
        );
        Decimal::from_sql(&Type::NUMERIC, &buf).unwrap()
    }

    #[test]
    fn display_keeps_the_scale() {
        for s in [
            "7.00",
            "0.10",
            "0",
            "0.000",
            "-7.50",
            "-0.01",
            "123456789012345678901234567890.123456789012345678901234567890",
            "-98765432109876543210",
            "0.0000001",
        ] {
            assert_eq!(dec(s).to_string(), s);
        }
    }

    #[test]
    fn display_normalizes_syntax() {
        for (input, shown) in [
            ("+1.5", "1.5"),
            (".5", "0.5"),
            ("5.", "5"),
            ("-0.00", "0.00"),
            ("1e-7", "0.0000001"),
            ("1.50e1", "15.0"),
            ("15e1", "150"),
            ("1.5E+3", "1500"),
            ("0.07e0", "0.07"),
            ("007", "7"),
        ] {
            assert_eq!(dec(input).to_string(), shown, "{input}");
        }
    }

    #[test]
    fn special_values() {
        for (input, shown) in [
            ("NaN", "NaN"),
            ("nan", "NaN"),
            ("-NaN", "NaN"),
            ("Infinity", "Infinity"),
            ("inf", "Infinity"),
            ("+Infinity", "Infinity"),
            ("-Infinity", "-Infinity"),
            ("-inf", "-Infinity"),
        ] {
            let d = dec(input);
            assert_eq!(d.to_string(), shown, "{input}");
            assert_eq!(d.scale(), None);
        }
    }

    #[test]
    fn rejects_malformed_input() {
        for s in [
            "",
            "-",
            ".",
            "1.2.3",
            "1e",
            "1e+",
            "e5",
            "1_000",
            " 1",
            "0x10",
            "sNaN",
            "1e131073",
            "Infinityx",
        ] {
            assert!(Decimal::from_str(s).is_err(), "{s:?} parsed");
        }
        assert_eq!(dec("1e131072").scale(), Some(0));
    }

    #[test]
    fn postgres_round_trip_keeps_the_scale() {
        for s in [
            "7.00",
            "0.10",
            "0",
            "0.00",
            "-12.3400",
            "100000000.00000001",
            "123456789012345678901234567890.123456789012345678901234567890",
            "NaN",
            "Infinity",
            "-Infinity",
        ] {
            let d = through_postgres(s);
            assert_eq!(d.to_string(), s);

            let mut buf = BytesMut::new();
            d.to_sql(&Type::NUMERIC, &mut buf).unwrap();
            let back = Decimal::from_sql(&Type::NUMERIC, &buf).unwrap();
            assert_eq!(back.to_string(), s);
        }
        assert_eq!(through_postgres("7.00").scale(), Some(2));
    }

    #[test]
    fn equality_and_hash_ignore_the_scale() {
        assert_eq!(dec("7.00"), dec("7.0"));
        assert_eq!(dec("7.00"), dec("7"));
        assert_eq!(hash(&dec("7.00")), hash(&dec("7")));
        assert_ne!(dec("7.00"), dec("7.01"));
        assert_eq!(dec("NaN"), dec("NaN"));
        assert_eq!(hash(&dec("NaN")), hash(&dec("-nan")));
        assert_ne!(dec("Infinity"), dec("-Infinity"));
        assert_eq!(
            PValue::Decimal(dec("1.10")),
            PValue::Decimal(dec("1.1")),
            "PValue equality follows Decimal's"
        );
    }

    #[test]
    fn order_is_total_with_nan_last() {
        let mut values: Vec<Decimal> = ["NaN", "1", "-Infinity", "Infinity", "-1.5", "0.00"]
            .into_iter()
            .map(dec)
            .collect();
        values.sort();
        let shown: Vec<String> = values.iter().map(Decimal::to_string).collect();
        assert_eq!(shown, ["-Infinity", "-1.5", "0.00", "1", "Infinity", "NaN"]);
    }

    #[test]
    fn arithmetic_scales() {
        assert_eq!((&dec("7.00") + &dec("0.5")).to_string(), "7.50");
        assert_eq!((&dec("7.00") - &dec("0.5")).to_string(), "6.50");
        assert_eq!((&dec("1.5") * &dec("2.0")).to_string(), "3.00");
        assert_eq!((&dec("7.00") / &dec("2")).to_string(), "3.50");
        assert_eq!((&dec("7.00") / &dec("2.0")).to_string(), "3.5");
        assert_eq!((&dec("1") / &dec("8")).to_string(), "0.125");
        assert_eq!((&dec("1") / &dec("3")).to_string(), "0.3333333333");
        assert_eq!((&dec("2") / &dec("3")).to_string(), "0.6666666667");
        assert_eq!((&(&dec("1") / &dec("3")) * &dec("3")).to_string(), "1");
        assert_eq!((&dec("-1") / &dec("3")).to_string(), "-0.3333333333");
    }

    #[test]
    fn arithmetic_with_special_values() {
        let cases = [
            ("Infinity", '+', "1", "Infinity"),
            ("Infinity", '+', "-Infinity", "NaN"),
            ("Infinity", '-', "Infinity", "NaN"),
            ("1", '-', "Infinity", "-Infinity"),
            ("NaN", '+', "1", "NaN"),
            ("Infinity", '*', "-2", "-Infinity"),
            ("-Infinity", '*', "-Infinity", "Infinity"),
            ("Infinity", '*', "0", "NaN"),
            ("1", '/', "0", "Infinity"),
            ("-1", '/', "0.0", "-Infinity"),
            ("0", '/', "0", "NaN"),
            ("Infinity", '/', "Infinity", "NaN"),
            ("-Infinity", '/', "2", "-Infinity"),
            ("Infinity", '/', "-2", "-Infinity"),
            ("1.00", '/', "Infinity", "0.00"),
        ];
        for (a, op, b, want) in cases {
            let (a, b) = (dec(a), dec(b));
            let got = match op {
                '+' => &a + &b,
                '-' => &a - &b,
                '*' => &a * &b,
                _ => &a / &b,
            };
            assert_eq!(got.to_string(), want, "{a} {op} {b}");
        }
    }

    #[test]
    fn conversions() {
        assert_eq!(i64::try_from(&dec("7.00")), Ok(7));
        assert!(i64::try_from(&dec("7.5")).is_err());
        assert!(i32::try_from(&dec("NaN")).is_err());
        assert!(i16::try_from(&dec("Infinity")).is_err());
        assert_eq!(f64::try_from(&dec("0.5")), Ok(0.5));
        assert!(f64::try_from(&dec("NaN")).unwrap().is_nan());
        assert_eq!(f64::try_from(&dec("-Infinity")), Ok(f64::NEG_INFINITY));
        let nan = f64::try_from(&dec("NaN")).unwrap();
        assert!(&dec("NaN") != nan, "NaN compares with floats as IEEE NaN");
        assert!(&dec("Infinity") == f64::INFINITY);
        assert!(&dec("Infinity") > f64::MAX);
        assert!(&dec("2.50") == 2.5);
        assert_eq!(Decimal::from(Rational::from(3u32)).to_string(), "3");
    }

    #[test]
    fn serializes_as_its_display_string() {
        for s in ["7.00", "NaN", "-Infinity"] {
            let json = serde_json::to_string(&PValue::Decimal(dec(s))).unwrap();
            assert_eq!(json, format!("\"{s}\""));
        }
    }
}
