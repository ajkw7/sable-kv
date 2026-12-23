//! Dates, times and intervals: parsing, formatting, arithmetic and `EXTRACT`.
//!
//! Dates count days and timestamps count microseconds since 1970-01-01, in the proleptic
//! Gregorian calendar. All of them lie between the years 1 and 9999.

use std::cmp::Ordering;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Result, SqlError};
use crate::sql::ast::BinaryOp;
use crate::types::{DataType, Value};

const SECOND: i64 = 1_000_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// 0001-01-01.
const MIN_DAY: i64 = -719_162;
/// 9999-12-31.
const MAX_DAY: i64 = 2_932_896;

/// A span of time. Its parts are separate because months and days differ in length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

impl Interval {
    /// Length for comparisons, with 30 days to the month.
    const fn length(self) -> i128 {
        (self.months as i128 * 30 + self.days as i128) * DAY as i128 + self.micros as i128
    }

    fn from_parts(months: i128, days: i128, micros: i128) -> Result<Self> {
        let parts = (
            i32::try_from(months),
            i32::try_from(days),
            i64::try_from(micros),
        );
        let (Ok(months), Ok(days), Ok(micros)) = parts else {
            return Err(SqlError::DatetimeOverflow("interval out of range".into()));
        };
        Ok(Self {
            months,
            days,
            micros,
        })
    }

    fn times(self, factor: i64) -> Result<Self> {
        let factor = i128::from(factor);
        Self::from_parts(
            i128::from(self.months) * factor,
            i128::from(self.days) * factor,
            i128::from(self.micros).saturating_mul(factor),
        )
    }

    fn plus(self, other: Self) -> Result<Self> {
        Self::from_parts(
            i128::from(self.months) + i128::from(other.months),
            i128::from(self.days) + i128::from(other.days),
            i128::from(self.micros) + i128::from(other.micros),
        )
    }
}

impl fmt::Display for Interval {
    /// Formats like PostgreSQL, for example `1 year 2 mons -3 days +04:05:06`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut is_empty = true;
        let mut after_negative = false;
        for (value, unit) in [
            (self.months / 12, "year"),
            (self.months % 12, "mon"),
            (self.days, "day"),
        ] {
            if value == 0 {
                continue;
            }
            let space = if is_empty { "" } else { " " };
            let sign = if after_negative && value > 0 { "+" } else { "" };
            let plural = if value == 1 { "" } else { "s" };
            write!(f, "{space}{sign}{value} {unit}{plural}")?;
            is_empty = false;
            after_negative = value < 0;
        }
        if is_empty || self.micros != 0 {
            let space = if is_empty { "" } else { " " };
            let sign = match self.micros < 0 {
                true => "-",
                false if after_negative => "+",
                false => "",
            };
            write!(f, "{space}{sign}")?;
            write_clock(f, self.micros.unsigned_abs())?;
        }
        Ok(())
    }
}

/// The functions whose value is the time at which the transaction began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentTime {
    /// `now()` and `CURRENT_TIMESTAMP`.
    TimestampTz,
    /// `LOCALTIMESTAMP`.
    Timestamp,
    /// `CURRENT_DATE`.
    Date,
    /// `CURRENT_TIME` and `LOCALTIME`.
    Time,
}

impl CurrentTime {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_uppercase().as_str() {
            "NOW" | "CURRENT_TIMESTAMP" | "TRANSACTION_TIMESTAMP" => Self::TimestampTz,
            "LOCALTIMESTAMP" => Self::Timestamp,
            "CURRENT_DATE" => Self::Date,
            "CURRENT_TIME" | "LOCALTIME" => Self::Time,
            _ => return None,
        })
    }

    /// Like [`Self::from_name`], for the functions that are written without parentheses.
    pub(crate) fn from_word(word: &str) -> Option<Self> {
        let is_call = ["NOW", "TRANSACTION_TIMESTAMP"].iter();
        match is_call.clone().any(|n| word.eq_ignore_ascii_case(n)) {
            true => None,
            false => Self::from_name(word),
        }
    }

    /// Returns the value at `now`, in microseconds since 1970.
    pub(crate) fn value(self, now: i64) -> Value {
        match self {
            Self::TimestampTz => Value::TimestampTz(now),
            Self::Timestamp => Value::Timestamp(now),
            Self::Date => Value::Date(split_days(now).0),
            Self::Time => Value::Time(split_days(now).1),
        }
    }

    /// Byte that stands for this function in the catalog.
    pub(crate) const fn tag(self) -> u8 {
        match self {
            Self::TimestampTz => 0,
            Self::Timestamp => 1,
            Self::Date => 2,
            Self::Time => 3,
        }
    }

    pub(crate) fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            0 => Ok(Self::TimestampTz),
            1 => Ok(Self::Timestamp),
            2 => Ok(Self::Date),
            3 => Ok(Self::Time),
            _ => Err(SqlError::Internal(format!("invalid default tag: {tag}"))),
        }
    }
}

/// Returns the time of the system clock in microseconds since 1970.
pub(crate) fn system_time() -> i64 {
    let micros = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_micros()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_micros()).map_or(i64::MIN, |m| -m),
    };
    micros.clamp(MIN_DAY * DAY, (MAX_DAY + 1) * DAY - 1)
}

/// Splits a timestamp into its day and the time of that day.
const fn split_days(micros: i64) -> (i32, i64) {
    (micros.div_euclid(DAY) as i32, micros.rem_euclid(DAY))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    // Counts from March, so that a leap day is the last day of its year.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Returns the year, month and day.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = (shifted_month + 2) % 12 + 1;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

/// Makes a date, if it lies in the supported years.
pub(crate) fn date_from_days(days: i64) -> Result<Value> {
    match i32::try_from(days) {
        Ok(date) if (MIN_DAY..=MAX_DAY).contains(&days) => Ok(Value::Date(date)),
        _ => Err(SqlError::DatetimeOverflow("date out of range".into())),
    }
}

fn check_timestamp(micros: i128) -> Result<i64> {
    let range = i128::from(MIN_DAY * DAY)..i128::from((MAX_DAY + 1) * DAY);
    match i64::try_from(micros) {
        Ok(checked) if range.contains(&micros) => Ok(checked),
        _ => Err(SqlError::DatetimeOverflow("timestamp out of range".into())),
    }
}

/// Makes a timestamp of type `ty`, if it lies in the supported years.
pub(crate) fn timestamp_from_micros(micros: i64, ty: DataType) -> Result<Value> {
    let micros = check_timestamp(micros.into())?;
    Ok(match ty {
        DataType::TimestampTz => Value::TimestampTz(micros),
        _ => Value::Timestamp(micros),
    })
}

/// Makes a time of day. The end of the day, 24:00:00, is one too.
pub(crate) fn time_from_micros(micros: i64) -> Result<Value> {
    if (0..=DAY).contains(&micros) {
        Ok(Value::Time(micros))
    } else {
        Err(SqlError::DatetimeOverflow("time out of range".into()))
    }
}

// ---------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------

fn write_date(f: &mut fmt::Formatter<'_>, days: i32) -> fmt::Result {
    let (year, month, day) = civil_from_days(days.into());
    write!(f, "{year:04}-{month:02}-{day:02}")
}

/// Writes `HH:MM:SS[.ffffff]` without trailing zeros.
fn write_clock(f: &mut fmt::Formatter<'_>, micros: u64) -> fmt::Result {
    let seconds = micros / SECOND as u64;
    write!(
        f,
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )?;
    let fraction = micros % SECOND as u64;
    if fraction != 0 {
        let digits = format!("{fraction:06}");
        write!(f, ".{}", digits.trim_end_matches('0'))?;
    }
    Ok(())
}

/// Writes a date, time, timestamp or interval, and nothing for other values.
pub(crate) fn write_value(f: &mut fmt::Formatter<'_>, value: &Value) -> fmt::Result {
    match value {
        Value::Date(days) => write_date(f, *days),
        Value::Time(micros) => write_clock(f, micros.unsigned_abs()),
        Value::Timestamp(micros) | Value::TimestampTz(micros) => {
            let (days, time) = split_days(*micros);
            write_date(f, days)?;
            f.write_str(" ")?;
            write_clock(f, time.unsigned_abs())?;
            if matches!(value, Value::TimestampTz(_)) {
                f.write_str("+00")?;
            }
            Ok(())
        }
        Value::Interval(interval) => write!(f, "{interval}"),
        _ => Ok(()),
    }
}

/// Reads through a date or time from left to right.
struct Reader<'a> {
    rest: &'a str,
}

impl<'a> Reader<'a> {
    fn eat(&mut self, c: char) -> bool {
        match self.rest.strip_prefix(c) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn skip_spaces(&mut self) {
        self.rest = self.rest.trim_start();
    }

    /// Takes the longest prefix whose characters all satisfy `accept`.
    fn take_while(&mut self, accept: impl Fn(char) -> bool) -> &'a str {
        let end = self.rest.find(|c| !accept(c)).unwrap_or(self.rest.len());
        let (taken, rest) = self.rest.split_at_checked(end).unwrap_or((self.rest, ""));
        self.rest = rest;
        taken
    }

    /// Reads a number of `min` to `max` digits.
    fn number(&mut self, min: usize, max: usize) -> Option<i64> {
        let digits = self.take_while(|c| c.is_ascii_digit());
        if !(min..=max).contains(&digits.len()) {
            return None;
        }
        digits.parse().ok()
    }

    /// Reads digits after a point as microseconds, rounded.
    fn fraction(&mut self) -> Option<i64> {
        let digits = self.take_while(|c| c.is_ascii_digit());
        let mut micros = 0;
        for i in 0..6 {
            let digit = digits.as_bytes().get(i).map_or(0, |b| i64::from(b - b'0'));
            micros = micros * 10 + digit;
        }
        let round_up = digits.as_bytes().get(6).is_some_and(|b| *b >= b'5');
        (!digits.is_empty()).then_some(micros + i64::from(round_up))
    }

    /// Reads `:MM[:SS[.ffffff]]` after the hours of a clock time.
    fn after_hours(&mut self) -> Option<(i64, i64, i64)> {
        if !self.eat(':') {
            return None;
        }
        let minutes = self.number(2, 2)?;
        if !self.eat(':') {
            return Some((minutes, 0, 0));
        }
        let seconds = self.number(2, 2)?;
        let fraction = if self.eat('.') { self.fraction()? } else { 0 };
        Some((minutes, seconds, fraction))
    }
}

/// What a text says about a date and time.
struct Parsed {
    day: Option<i64>,
    time: Option<i64>,
    /// Distance from UTC, positive to the east.
    offset: i64,
}

fn parse(text: &str, ty: DataType) -> Result<Parsed> {
    let syntax =
        || SqlError::InvalidDatetime(format!("invalid input syntax for type {ty}: \"{text}\""));
    let range =
        || SqlError::DatetimeOverflow(format!("date/time field value out of range: \"{text}\""));
    let mut reader = Reader { rest: text.trim() };
    let mut parsed = Parsed {
        day: None,
        time: None,
        offset: 0,
    };

    let first = reader.rest.find(|c: char| !c.is_ascii_digit());
    if first.is_some_and(|end| reader.rest.as_bytes().get(end) == Some(&b'-')) {
        let year = reader.number(4, 4).ok_or_else(syntax)?;
        let mut part = || {
            let number = reader.eat('-').then(|| reader.number(1, 2));
            number.flatten().ok_or_else(syntax)
        };
        let (month, day) = (part()?, part()?);
        if year == 0
            || !(1..=12).contains(&month)
            || !(1..=days_in_month(year, month)).contains(&day)
        {
            return Err(range());
        }
        parsed.day = Some(days_from_civil(year, month, day));
        if reader.rest.is_empty() {
            return Ok(parsed);
        }
        if !reader.eat('T') && !reader.eat('t') {
            if !reader.rest.starts_with(char::is_whitespace) {
                return Err(syntax());
            }
            reader.skip_spaces();
        }
    }

    let hours = reader.number(1, 2).ok_or_else(syntax)?;
    let (minutes, seconds, fraction) = reader.after_hours().ok_or_else(syntax)?;
    let time = hours * HOUR + minutes * MINUTE + seconds * SECOND + fraction;
    if minutes > 59 || seconds > 59 || time > DAY {
        return Err(range());
    }
    parsed.time = Some(time);

    reader.skip_spaces();
    let word = reader.take_while(|c| c.is_ascii_alphabetic() || matches!(c, '/' | '_'));
    if !word.is_empty() {
        if !is_utc(word) {
            return Err(SqlError::InvalidDatetime(format!(
                "time zone \"{word}\" is not supported, only UTC and offsets such as +02:00"
            )));
        }
    } else if !reader.rest.is_empty() {
        let is_west = reader.eat('-');
        if !is_west && !reader.eat('+') {
            return Err(syntax());
        }
        let digits = reader.take_while(|c| c.is_ascii_digit());
        let (hours, minutes) = match digits.len() {
            1 | 2 if reader.eat(':') => (digits, reader.take_while(|c| c.is_ascii_digit())),
            1 | 2 => (digits, "00"),
            4 => digits.split_at_checked(2).ok_or_else(syntax)?,
            _ => return Err(syntax()),
        };
        if minutes.len() != 2 {
            return Err(syntax());
        }
        let (hours, minutes) = (hours.parse::<i64>().ok(), minutes.parse::<i64>().ok());
        let (Some(hours), Some(minutes)) = (hours, minutes) else {
            return Err(syntax());
        };
        if hours > 15 || minutes > 59 {
            return Err(range());
        }
        let offset = hours * HOUR + minutes * MINUTE;
        parsed.offset = if is_west { -offset } else { offset };
    }
    if reader.rest.is_empty() {
        Ok(parsed)
    } else {
        Err(syntax())
    }
}

/// Returns whether `zone` is a name of UTC.
pub(crate) fn is_utc(zone: &str) -> bool {
    ["UTC", "Z", "GMT", "Etc/UTC", "UCT", "Zulu"]
        .iter()
        .any(|name| zone.eq_ignore_ascii_case(name))
}

/// Reads a text as a value of the date or time type `ty`.
///
/// An offset counts only for `TIMESTAMP WITH TIME ZONE`, and a time only for types that have
/// one, as in PostgreSQL.
fn parse_value(text: &str, ty: DataType) -> Result<Value> {
    if ty == DataType::Interval {
        return parse_interval(text).map(Value::Interval);
    }
    let parsed = parse(text, ty)?;
    let missing =
        || SqlError::InvalidDatetime(format!("invalid input syntax for type {ty}: \"{text}\""));
    if ty == DataType::Time {
        return time_from_micros(parsed.time.ok_or_else(missing)?);
    }
    let day = parsed.day.ok_or_else(missing)?;
    if ty == DataType::Date {
        return date_from_days(day);
    }
    let local = day * DAY + parsed.time.unwrap_or(0);
    let is_zoned = ty == DataType::TimestampTz;
    timestamp_from_micros(local - if is_zoned { parsed.offset } else { 0 }, ty)
}

/// Reads an interval such as `1 year 2 months -3 days 04:05:06.7`, or `2 hours ago`.
fn parse_interval(text: &str) -> Result<Interval> {
    let syntax = || {
        SqlError::InvalidDatetime(format!(
            "invalid input syntax for type interval: \"{text}\""
        ))
    };
    let mut reader = Reader { rest: text.trim() };
    let (mut months, mut days, mut micros) = (0i128, 0i128, 0i128);
    if reader.rest.is_empty() {
        return Err(syntax());
    }
    while !reader.rest.is_empty() {
        let is_negative = reader.eat('-');
        if !is_negative {
            reader.eat('+');
        }
        let sign = if is_negative { -1 } else { 1 };
        let whole = i128::from(reader.number(1, 18).ok_or_else(syntax)?);
        if reader.rest.starts_with(':') {
            let (minutes, seconds, fraction) = reader.after_hours().ok_or_else(syntax)?;
            if minutes > 59 || seconds > 59 {
                return Err(syntax());
            }
            let rest = minutes * MINUTE + seconds * SECOND + fraction;
            micros += sign * (whole * i128::from(HOUR) + i128::from(rest));
        } else {
            let fraction = if reader.eat('.') {
                i128::from(reader.fraction().ok_or_else(syntax)?)
            } else {
                0
            };
            reader.skip_spaces();
            let unit = reader.take_while(|c| c.is_ascii_alphabetic());
            // The fraction is in millionths of the unit.
            let mut add_time = |length: i64| {
                let length = i128::from(length);
                micros += sign * (whole * length + fraction * length / i128::from(SECOND));
            };
            let mut months_per_unit = 0;
            match unit.to_ascii_lowercase().as_str() {
                "us" | "usec" | "usecs" | "microsecond" | "microseconds" => add_time(1),
                "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => {
                    add_time(SECOND / 1000);
                }
                "" | "s" | "sec" | "secs" | "second" | "seconds" => add_time(SECOND),
                "m" | "min" | "mins" | "minute" | "minutes" => add_time(MINUTE),
                "h" | "hr" | "hrs" | "hour" | "hours" => add_time(HOUR),
                day @ ("d" | "day" | "days" | "w" | "week" | "weeks") => {
                    let length = if day.starts_with('w') { 7 } else { 1 };
                    // In millionths of a day, of which there are `DAY / SECOND` to a second.
                    let part = fraction * length;
                    days += sign * (whole * length + part / i128::from(SECOND));
                    micros += sign * (part % i128::from(SECOND)) * i128::from(DAY / SECOND);
                }
                "mon" | "mons" | "month" | "months" => months_per_unit = 1,
                "y" | "yr" | "yrs" | "year" | "years" => months_per_unit = 12,
                "decade" | "decades" => months_per_unit = 120,
                "century" | "centuries" => months_per_unit = 1200,
                _ => return Err(syntax()),
            }
            if months_per_unit != 0 {
                if fraction != 0 {
                    return Err(SqlError::InvalidDatetime(format!(
                        "fractions of months and years are not supported: \"{text}\""
                    )));
                }
                months += sign * whole * months_per_unit;
            }
        }
        reader.skip_spaces();
        if reader.rest.eq_ignore_ascii_case("ago") {
            (months, days, micros) = (-months, -days, -micros);
            break;
        }
    }
    Interval::from_parts(months, days, micros)
}

// ---------------------------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------------------------

/// Returns the point in time that a date or timestamp stands for.
const fn instant(value: &Value) -> Option<i64> {
    match value {
        Value::Date(days) => Some(*days as i64 * DAY),
        Value::Timestamp(micros) | Value::TimestampTz(micros) => Some(*micros),
        _ => None,
    }
}

/// Returns a number by which values of the same kind compare: one kind for dates and
/// timestamps, one for times and one for intervals. The first number tells the kinds apart.
pub(crate) const fn order_key(value: &Value) -> Option<(u8, i128)> {
    match value {
        Value::Time(micros) => Some((1, *micros as i128)),
        Value::Interval(interval) => Some((2, interval.length())),
        other => match instant(other) {
            Some(micros) => Some((0, micros as i128)),
            None => None,
        },
    }
}

/// Compares two values of the same kind.
pub(crate) fn compare(left: &Value, right: &Value) -> Option<Ordering> {
    match (order_key(left)?, order_key(right)?) {
        ((a, x), (b, y)) if a == b => Some(x.cmp(&y)),
        _ => None,
    }
}

/// Converts from or to a date or time type. Returns `None` if neither type is one, or if there
/// is no such conversion.
pub(crate) fn cast(value: &Value, target: DataType) -> Option<Result<Value>> {
    if value.data_type() == target && target.is_datetime() {
        return Some(Ok(value.clone()));
    }
    let split = instant(value).map(split_days);
    Some(match (value, target) {
        (Value::Text(text), _) if target.is_datetime() => parse_value(text, target),
        (_, DataType::Text) if value.data_type().is_datetime() => {
            Ok(Value::Text(value.to_string()))
        }
        (_, DataType::Date) => Ok(Value::Date(split?.0)),
        (Value::Timestamp(_) | Value::TimestampTz(_), DataType::Time) => Ok(Value::Time(split?.1)),
        (_, DataType::Timestamp) => Ok(Value::Timestamp(instant(value)?)),
        (_, DataType::TimestampTz) => Ok(Value::TimestampTz(instant(value)?)),
        (Value::Time(micros), DataType::Interval) => Ok(Value::Interval(Interval {
            micros: *micros,
            ..Interval::default()
        })),
        (Value::Interval(interval), DataType::Time) => {
            Ok(Value::Time(interval.micros.rem_euclid(DAY)))
        }
        _ => return None,
    })
}

/// Returns the type of `left op right` if one of them is a date or time type.
pub(crate) fn result_type(op: BinaryOp, left: DataType, right: DataType) -> Option<DataType> {
    use DataType::{Date, Int64, Interval, Time, Timestamp, TimestampTz};
    Some(match (op, left, right) {
        (BinaryOp::Add | BinaryOp::Sub, Date, Int64) | (BinaryOp::Add, Int64, Date) => Date,
        (BinaryOp::Add, Date, Time) | (BinaryOp::Add, Time, Date) => Timestamp,
        (BinaryOp::Add | BinaryOp::Sub, Date | Timestamp, Interval)
        | (BinaryOp::Add, Interval, Date | Timestamp) => Timestamp,
        (BinaryOp::Add | BinaryOp::Sub, TimestampTz, Interval)
        | (BinaryOp::Add, Interval, TimestampTz) => TimestampTz,
        (BinaryOp::Add | BinaryOp::Sub, Time, Interval) | (BinaryOp::Add, Interval, Time) => Time,
        (BinaryOp::Add | BinaryOp::Sub, Interval, Interval) => Interval,
        (BinaryOp::Mul, Interval, Int64) | (BinaryOp::Mul, Int64, Interval) => Interval,
        (BinaryOp::Sub, Date, Date) => Int64,
        (BinaryOp::Sub, Time, Time) => Interval,
        (BinaryOp::Sub, Date | Timestamp | TimestampTz, Date | Timestamp | TimestampTz) => Interval,
        _ => return None,
    })
}

/// Adds the months, then the days, then the time of an interval.
fn shift(micros: i64, by: Interval) -> Result<i64> {
    let (days, time) = split_days(micros);
    let (year, month, day) = civil_from_days(days.into());
    let months = year * 12 + month - 1 + i64::from(by.months);
    let (year, month) = (months.div_euclid(12), months.rem_euclid(12) + 1);
    // The 31st becomes the last day of a shorter month.
    let day = day.min(days_in_month(year, month));
    let days = days_from_civil(year, month, day) + i64::from(by.days);
    check_timestamp(i128::from(days) * i128::from(DAY) + i128::from(time) + i128::from(by.micros))
}

/// Computes `left op right` if one of them is a date or time and there is such an operator.
pub(crate) fn arithmetic(op: BinaryOp, left: &Value, right: &Value) -> Option<Result<Value>> {
    let ty = result_type(op, left.data_type(), right.data_type())?;
    // Subtraction is not commutative, but the other operators are.
    let is_sub = op == BinaryOp::Sub;
    let negated = |interval: &Interval| match is_sub {
        true => interval.times(-1),
        false => Ok(*interval),
    };
    Some(match (left, right) {
        (Value::Date(days), Value::Int64(n)) | (Value::Int64(n), Value::Date(days)) => {
            let sum = match is_sub {
                true => i64::from(*days).checked_sub(*n),
                false => i64::from(*days).checked_add(*n),
            };
            date_from_days(sum.unwrap_or(i64::MAX))
        }
        (Value::Date(a), Value::Date(b)) => Ok(Value::Int64(i64::from(*a) - i64::from(*b))),
        (Value::Date(days), Value::Time(time)) | (Value::Time(time), Value::Date(days)) => {
            timestamp_from_micros(i64::from(*days) * DAY + time, ty)
        }
        (Value::Interval(a), Value::Interval(b)) => {
            negated(b).and_then(|b| a.plus(b)).map(Value::Interval)
        }
        (Value::Interval(interval), Value::Int64(n))
        | (Value::Int64(n), Value::Interval(interval)) => interval.times(*n).map(Value::Interval),
        (Value::Time(time), Value::Interval(interval))
        | (Value::Interval(interval), Value::Time(time)) => {
            // Only the time of the interval counts, and midnight is passed in both directions.
            let by = interval.micros % DAY;
            let moved = if is_sub { time - by } else { time + by };
            Ok(Value::Time(moved.rem_euclid(DAY)))
        }
        (Value::Time(a), Value::Time(b)) => Ok(Value::Interval(Interval {
            micros: a - b,
            ..Interval::default()
        })),
        (point, Value::Interval(interval)) | (Value::Interval(interval), point) => {
            let start = instant(point)?;
            negated(interval)
                .and_then(|by| shift(start, by))
                .and_then(|micros| timestamp_from_micros(micros, ty))
        }
        _ => {
            let micros = instant(left)? - instant(right)?;
            Ok(Value::Interval(Interval {
                months: 0,
                days: (micros / DAY) as i32,
                micros: micros % DAY,
            }))
        }
    })
}

/// Evaluates `EXTRACT(field FROM value)`.
pub(crate) fn extract(field: &str, value: &Value) -> Result<Value> {
    let ty = value.data_type();
    let name = field.to_ascii_lowercase();
    let unsupported =
        || SqlError::Unsupported(format!("field \"{field}\" is not supported for type {ty}"));

    let (years, month, day, time) = match value {
        Value::Null => return Ok(Value::Null),
        Value::Interval(i) => (
            i64::from(i.months / 12),
            i64::from(i.months % 12),
            i64::from(i.days),
            Some(i.micros),
        ),
        Value::Time(micros) => (0, 0, 0, Some(*micros)),
        other => {
            let micros = instant(other).ok_or_else(|| {
                SqlError::TypeMismatch(format!("cannot extract a field from {ty}"))
            })?;
            let (days, time) = split_days(micros);
            let (year, month, day) = civil_from_days(days.into());
            (year, month, day, (ty != DataType::Date).then_some(time))
        }
    };

    if name == "epoch" {
        let seconds = |micros: i64| micros as f64 / SECOND as f64;
        return Ok(Value::Float64(match value {
            Value::Interval(i) => {
                // A year has 365.25 days here, and a month 30.
                let whole = years * 31_557_600 + (month * 30 + day) * 86_400;
                whole as f64 + seconds(i.micros)
            }
            Value::Time(micros) => seconds(*micros),
            other => seconds(instant(other).unwrap_or(0)),
        }));
    }

    // Fields of the time of day.
    let of_time = |time: i64| {
        Some(match name.as_str() {
            "hour" => (time / HOUR) as f64,
            "minute" => (time % HOUR / MINUTE) as f64,
            "second" => (time % MINUTE) as f64 / SECOND as f64,
            "millisecond" | "milliseconds" => (time % MINUTE) as f64 / 1000.0,
            "microsecond" | "microseconds" => (time % MINUTE) as f64,
            _ => return None,
        })
    };
    if let Some(found) = time.and_then(of_time) {
        return Ok(Value::Float64(found));
    }
    if matches!(value, Value::Time(_)) {
        return Err(unsupported());
    }

    let shared = match name.as_str() {
        "year" => Some(years),
        "month" => Some(month),
        "day" => Some(day),
        _ => None,
    };
    if let Some(found) = shared {
        return Ok(Value::Float64(found as f64));
    }
    let Some(micros) = instant(value) else {
        return Err(unsupported());
    };

    let days = i64::from(split_days(micros).0);
    let weekday = (days + 3).rem_euclid(7) + 1; // Monday is 1.
    // An ISO week belongs to the year of its Thursday.
    let thursday = days - weekday + 4;
    let iso_year = civil_from_days(thursday).0;
    Ok(Value::Float64(match name.as_str() {
        "quarter" => (month + 2) / 3,
        "dow" => weekday % 7,
        "isodow" => weekday,
        "doy" => days - days_from_civil(years, 1, 1) + 1,
        "week" => (thursday - days_from_civil(iso_year, 1, 1)) / 7 + 1,
        "isoyear" => iso_year,
        "decade" => years / 10,
        "century" => (years + 99) / 100,
        "millennium" => (years + 999) / 1000,
        "timezone" | "timezone_hour" | "timezone_minute" if ty == DataType::TimestampTz => 0,
        _ => return Err(unsupported()),
    } as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_day_has_its_own_date() {
        let (mut year, mut month, mut day) = (1, 1, 1);
        for days in MIN_DAY..=MAX_DAY {
            assert_eq!(civil_from_days(days), (year, month, day));
            assert_eq!(days_from_civil(year, month, day), days);
            day += 1;
            if day > days_in_month(year, month) {
                (month, day) = (month + 1, 1);
            }
            if month > 12 {
                (year, month) = (year + 1, 1);
            }
        }
        assert_eq!((year, month, day), (10_000, 1, 1));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }
}
