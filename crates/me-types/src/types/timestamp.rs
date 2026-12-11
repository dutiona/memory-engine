use std::fmt;
use std::ops::{Add, Sub};
use std::str::FromStr;
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use time::{Date, Month, OffsetDateTime, Time, UtcOffset};

pub use time::Duration;

const NANOS_PER_SECOND: u32 = 1_000_000_000;
const MIN_YEAR: i32 = -262_143;
const MAX_YEAR: i32 = 262_142;

/// An instant in UTC. Serde uses a UTC suffix of `Z` and 0, 3, 6, or 9
/// fractional digits, whichever preserves the value with the fewest digits.
///
/// # Examples
///
/// ```
/// use me_types::types::{Duration, Timestamp};
///
/// let start: Timestamp = "2026-03-19T10:00:00.120Z".parse()?;
/// assert_eq!((start + Duration::seconds(1)).to_utc_millis(), "2026-03-19T10:00:01.120Z");
/// # Ok::<(), me_types::types::ParseTimestampError>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    unix_seconds: i64,
    // Values >= 1e9 keep a leap value ordered after its preceding second.
    nanos: u32,
}

/// Why a timestamp could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseTimestampError {
    #[error("input contains invalid characters")]
    Invalid,
    #[error("input is out of range")]
    OutOfRange,
    #[error("premature end of input")]
    TooShort,
    #[error("trailing input")]
    Trailing,
}

impl Timestamp {
    /// The latest supported UTC timestamp.
    pub const MAX: Self = {
        let Ok(date) = Date::from_calendar_date(MAX_YEAR, Month::December, 31) else {
            panic!("maximum timestamp date is valid");
        };
        let Ok(time) = Time::from_hms_nano(23, 59, 59, NANOS_PER_SECOND - 1) else {
            panic!("maximum timestamp time is valid");
        };
        Self {
            unix_seconds: OffsetDateTime::new_utc(date, time).unix_timestamp(),
            nanos: NANOS_PER_SECOND - 1,
        }
    };

    /// Read the current system clock in UTC.
    #[must_use]
    pub fn now() -> Self {
        Self::from_utc(OffsetDateTime::now_utc(), false)
    }

    /// Construct a UTC timestamp from Unix seconds and a subsecond value. A leap
    /// second uses 1,000,000,000 through 1,999,999,999 nanoseconds at second 59.
    /// Returns `None` if the combination or calendar year is out of range.
    #[must_use]
    pub fn from_timestamp(seconds: i64, nanos: u32) -> Option<Self> {
        let leap = nanos >= NANOS_PER_SECOND;
        if leap && (seconds.rem_euclid(60) != 59 || nanos >= 2 * NANOS_PER_SECOND) {
            return None;
        }
        let epoch_nanos = i128::from(seconds) * i128::from(NANOS_PER_SECOND)
            + i128::from(nanos % NANOS_PER_SECOND);
        Self::in_range(
            OffsetDateTime::from_unix_timestamp_nanos(epoch_nanos).ok()?,
            leap,
        )
    }

    /// Construct a UTC timestamp from Unix milliseconds, returning `None` on overflow.
    #[must_use]
    pub fn from_timestamp_millis(millis: i64) -> Option<Self> {
        let instant =
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis) * 1_000_000).ok()?;
        Self::in_range(instant, false)
    }

    /// Construct a UTC timestamp from calendar components, returning `None` for invalid dates.
    #[must_use]
    pub fn from_ymd_hms(
        year: i32,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: u8,
    ) -> Option<Self> {
        Self::from_parts(year, month, day, hour, minute, (second, 0), UtcOffset::UTC)
    }

    fn from_parts(
        year: i32,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: (u8, u32),
        offset: UtcOffset,
    ) -> Option<Self> {
        if !(MIN_YEAR..=MAX_YEAR).contains(&year) {
            return None;
        }
        let date = Date::from_calendar_date(year, Month::try_from(month).ok()?, day).ok()?;
        let (second, nanos) = second;
        let leap = second == 60;
        let time = Time::from_hms_nano(hour, minute, if leap { 59 } else { second }, nanos).ok()?;
        let local = OffsetDateTime::new_in_offset(date, time, offset);
        Self::in_range(local.checked_to_offset(UtcOffset::UTC)?, leap)
    }

    fn in_range(instant: OffsetDateTime, leap: bool) -> Option<Self> {
        (MIN_YEAR..=MAX_YEAR)
            .contains(&instant.year())
            .then(|| Self::from_utc(instant, leap))
    }

    fn from_utc(instant: OffsetDateTime, leap: bool) -> Self {
        Self {
            unix_seconds: instant.unix_timestamp(),
            nanos: instant.nanosecond() + u32::from(leap) * NANOS_PER_SECOND,
        }
    }

    fn instant(self) -> OffsetDateTime {
        let nanos = i128::from(self.unix_seconds) * i128::from(NANOS_PER_SECOND)
            + i128::from(self.nanos % NANOS_PER_SECOND);
        OffsetDateTime::from_unix_timestamp_nanos(nanos).expect("timestamp is in range")
    }

    const fn is_leap(self) -> bool {
        self.nanos >= NANOS_PER_SECOND
    }

    /// Read a timestamp with a four-digit year, padded components, and a required
    /// UTC designator or numeric offset with a colon. Offsets are normalized to UTC.
    ///
    /// # Errors
    ///
    /// Returns an error when the input is malformed or out of range.
    pub fn parse_rfc3339(input: &str) -> Result<Self, ParseTimestampError> {
        use ParseTimestampError::{Invalid, OutOfRange, TooShort};
        let prefix: &[u8; 19] = input
            .as_bytes()
            .get(..19)
            .ok_or(TooShort)?
            .try_into()
            .map_err(|_| Invalid)?;
        let [
            y1,
            y2,
            y3,
            y4,
            b'-',
            m1,
            m2,
            b'-',
            d1,
            d2,
            b'T' | b't' | b' ',
            h1,
            h2,
            b':',
            i1,
            i2,
            b':',
            s1,
            s2,
        ] = *prefix
        else {
            return Err(Invalid);
        };
        let year = i32::from(two_digits(y1, y2)?) * 100 + i32::from(two_digits(y3, y4)?);
        let mut tail = input.get(19..).ok_or(Invalid)?;
        let nanos = fraction(&mut tail)?;
        let offset = read_offset(tail, false)?;
        Self::from_parts(
            year,
            two_digits(m1, m2)?,
            two_digits(d1, d2)?,
            two_digits(h1, h2)?,
            two_digits(i1, i2)?,
            (two_digits(s1, s2)?, nanos),
            offset,
        )
        .ok_or(OutOfRange)
    }

    /// Read the bootstrap and order-key calendar form `YYYY-MM-DDTHH:MM:SS` as UTC.
    ///
    /// # Errors
    ///
    /// Returns an error when the input is malformed or out of range.
    pub fn parse_naive_utc(input: &str) -> Result<Self, ParseTimestampError> {
        parse_calendar(input, CalendarSyntax::Naive)
    }

    /// Read a bootstrap calendar date and return midnight UTC.
    ///
    /// # Errors
    ///
    /// Returns an error when the input is malformed or out of range.
    pub fn parse_date_utc(input: &str) -> Result<Self, ParseTimestampError> {
        parse_calendar(input, CalendarSyntax::Date)
    }

    /// Return Unix seconds, using the preceding second for a leap-second value.
    #[must_use]
    pub const fn timestamp(self) -> i64 {
        self.unix_seconds
    }

    /// Return Unix microseconds, including the carried microseconds of a leap value.
    #[must_use]
    pub fn timestamp_micros(self) -> i64 {
        self.timestamp() * 1_000_000 + i64::from(self.timestamp_subsec_nanos() / 1_000)
    }

    /// Return the fractional nanoseconds, including the extra second for a leap value.
    #[must_use]
    pub const fn timestamp_subsec_nanos(self) -> u32 {
        self.nanos
    }

    /// Return the fractional milliseconds, including the extra second for a leap value.
    #[must_use]
    pub const fn timestamp_subsec_millis(self) -> u32 {
        self.timestamp_subsec_nanos() / 1_000_000
    }

    /// Return the UTC calendar year.
    #[must_use]
    pub fn year(self) -> i32 {
        self.instant().year()
    }

    /// Drop the fraction and any leap marker, keeping the Unix second.
    #[must_use]
    pub const fn truncate_to_second(self) -> Self {
        Self { nanos: 0, ..self }
    }

    /// Add a duration, returning `None` when the result leaves the supported calendar.
    #[must_use]
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let duration = if self.is_leap() {
            let frac = i128::from(self.timestamp_subsec_nanos()) + duration.whole_nanoseconds();
            if (0..i128::from(2 * NANOS_PER_SECOND)).contains(&frac) {
                return Self::from_timestamp(self.timestamp(), u32::try_from(frac).ok()?);
            }
            if frac < 0 {
                duration.checked_add(Duration::seconds(1))?
            } else {
                duration
            }
        } else {
            duration
        };
        Self::in_range(self.instant().checked_add(duration)?, false)
    }

    /// Write the storage form with an explicit `+00:00` and adaptive fractional precision.
    #[must_use]
    pub fn to_rfc3339(&self) -> String {
        self.with_format('T', self.adaptive_digits(), "+00:00")
    }

    /// Write the lifecycle event form, with whole seconds and a `Z` suffix.
    #[must_use]
    pub fn to_utc_seconds(self) -> String {
        self.with_format('T', 0, "Z")
    }

    /// Write the transcript form with exactly three fractional digits and a `Z` suffix.
    #[must_use]
    pub fn to_utc_millis(self) -> String {
        self.with_format('T', 3, "Z")
    }

    /// Write the receipt form with exactly six fractional digits and a `Z` suffix.
    #[must_use]
    pub fn to_utc_micros(self) -> String {
        self.with_format('T', 6, "Z")
    }

    /// Write the UTC calendar date for display.
    #[must_use]
    pub fn format_date(self) -> String {
        let (year, month, day) = self.instant().to_calendar_date();
        format!("{}-{:02}-{day:02}", Year(year), u8::from(month))
    }

    /// Write UTC date and time through the minute, with a space separator.
    #[must_use]
    pub fn format_minute(self) -> String {
        let instant = self.instant();
        let (year, month, day) = instant.to_calendar_date();
        format!(
            "{}-{:02}-{day:02} {:02}:{:02}",
            Year(year),
            u8::from(month),
            instant.hour(),
            instant.minute(),
        )
    }

    /// Write UTC date and time through the second, with a space separator.
    #[must_use]
    pub fn format_second(self) -> String {
        self.with_format(' ', 0, "")
    }

    /// Write the compact UTC calendar fields used in archive filenames.
    #[must_use]
    pub fn format_compact(self) -> String {
        let instant = self.instant();
        let (year, month, day) = instant.to_calendar_date();
        let second = instant.second() + u8::from(self.is_leap());
        format!(
            "{}{:02}{day:02}{:02}{:02}{second:02}",
            Year(year),
            u8::from(month),
            instant.hour(),
            instant.minute(),
        )
    }

    fn with_format(self, separator: char, digits: u32, suffix: &str) -> String {
        let mut result = String::with_capacity(35);
        self.write(&mut result, separator, digits, suffix)
            .expect("writing to a String is infallible");
        result
    }

    fn write(
        self,
        out: &mut impl fmt::Write,
        separator: char,
        digits: u32,
        suffix: &str,
    ) -> fmt::Result {
        let instant = self.instant();
        let (year, month, day) = instant.to_calendar_date();
        let second = instant.second() + u8::from(self.is_leap());
        write!(
            out,
            "{}-{:02}-{day:02}{separator}{:02}:{:02}:{second:02}",
            Year(year),
            u8::from(month),
            instant.hour(),
            instant.minute(),
        )?;
        if digits > 0 {
            let fraction = instant.nanosecond() / 10_u32.pow(9 - digits);
            write!(out, ".{fraction:0width$}", width = digits as usize)?;
        }
        out.write_str(suffix)
    }

    const fn adaptive_digits(self) -> u32 {
        match self.nanos % NANOS_PER_SECOND {
            0 => 0,
            n if n % 1_000_000 == 0 => 3,
            n if n % 1_000 == 0 => 6,
            _ => 9,
        }
    }
}

struct Year(i32);

impl fmt::Display for Year {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            0..=9999 => write!(out, "{:04}", self.0),
            year => write!(out, "{year:+05}"),
        }
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(out, 'T', self.adaptive_digits(), "Z")
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(out, ' ', self.adaptive_digits(), " UTC")
    }
}

impl From<SystemTime> for Timestamp {
    fn from(time: SystemTime) -> Self {
        Self::in_range(OffsetDateTime::from(time), false)
            .expect("system time is outside the supported calendar")
    }
}

impl Add<Duration> for Timestamp {
    type Output = Self;

    fn add(self, duration: Duration) -> Self {
        self.checked_add(duration)
            .expect("timestamp addition overflow")
    }
}

impl Sub<Duration> for Timestamp {
    type Output = Self;

    fn sub(self, duration: Duration) -> Self {
        let negated = Duration::ZERO
            .checked_sub(duration)
            .expect("timestamp subtraction overflow");
        self.checked_add(negated)
            .expect("timestamp subtraction overflow")
    }
}

impl Sub for Timestamp {
    type Output = Duration;

    fn sub(self, other: Self) -> Duration {
        let mut duration = self.instant() - other.instant();
        let left_sec = self.timestamp().rem_euclid(86_400);
        let right_sec = other.timestamp().rem_euclid(86_400);
        // The legacy subtraction counts a leap fraction at an endpoint only
        // when that second of day has not already been counted in the span.
        if self.is_leap() && left_sec >= right_sec {
            duration += Duration::seconds(1);
        }
        if other.is_leap() && right_sec >= left_sec {
            duration -= Duration::seconds(1);
        }
        duration
    }
}

impl FromStr for Timestamp {
    type Err = ParseTimestampError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        parse_calendar(input, CalendarSyntax::Offset)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Wire(Timestamp);

        impl fmt::Display for Wire {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.write(out, 'T', self.0.adaptive_digits(), "Z")
            }
        }

        serializer.collect_str(&Wire(*self))
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = Timestamp;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("an RFC 3339 formatted date and time string")
            }

            fn visit_str<E: de::Error>(self, input: &str) -> Result<Timestamp, E> {
                input.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CalendarSyntax {
    Date,
    Naive,
    Offset,
}

fn parse_calendar(
    mut input: &str,
    syntax: CalendarSyntax,
) -> Result<Timestamp, ParseTimestampError> {
    use ParseTimestampError::{Invalid, OutOfRange, TooShort, Trailing};
    let relaxed = syntax == CalendarSyntax::Offset;
    input = input.trim_start();
    let (year_sign, year_width) = match input.as_bytes().first() {
        Some(b'+') => (1, usize::MAX),
        Some(b'-') => (-1, usize::MAX),
        _ => (1, 4),
    };
    if year_width != 4 {
        input = &input[1..];
    }
    let year = year_sign * number::<i32>(&mut input, year_width)?;
    calendar_separator(&mut input, '-', relaxed)?;
    let month = calendar_number(&mut input)?;
    calendar_separator(&mut input, '-', relaxed)?;
    let day = calendar_number(&mut input)?;
    if syntax == CalendarSyntax::Date {
        if !input.is_empty() {
            return Err(Trailing);
        }
        return Timestamp::from_ymd_hms(year, month, day, 0, 0, 0).ok_or(OutOfRange);
    }
    match input.as_bytes().first() {
        Some(b'T') => (),
        Some(b't' | b' ') if relaxed => (),
        Some(_) => return Err(Invalid),
        None => return Err(TooShort),
    }
    input = &input[1..];
    let hour = calendar_number(&mut input)?;
    calendar_separator(&mut input, ':', relaxed)?;
    let minute = calendar_number(&mut input)?;
    calendar_separator(&mut input, ':', relaxed)?;
    let second = calendar_number(&mut input)?;
    let (nanos, offset) = if relaxed {
        (fraction(&mut input)?, read_offset(input.trim(), true)?)
    } else {
        if !input.is_empty() {
            return Err(Trailing);
        }
        (0, UtcOffset::UTC)
    };
    Timestamp::from_parts(year, month, day, hour, minute, (second, nanos), offset).ok_or(OutOfRange)
}

fn calendar_number(input: &mut &str) -> Result<u8, ParseTimestampError> {
    *input = input.trim_start();
    number(input, 2)
}

fn calendar_separator(
    input: &mut &str,
    separator: char,
    relaxed: bool,
) -> Result<(), ParseTimestampError> {
    if relaxed {
        *input = input.trim_start();
    }
    *input = input.strip_prefix(separator).ok_or({
        if input.is_empty() {
            ParseTimestampError::TooShort
        } else {
            ParseTimestampError::Invalid
        }
    })?;
    Ok(())
}

fn number<T: FromStr>(input: &mut &str, width: usize) -> Result<T, ParseTimestampError> {
    let count = input
        .bytes()
        .take(width)
        .take_while(u8::is_ascii_digit)
        .count();
    match count {
        0 if input.is_empty() => Err(ParseTimestampError::TooShort),
        0 => Err(ParseTimestampError::Invalid),
        count => {
            let (digits, tail) = input.split_at(count);
            *input = tail;
            digits.parse().map_err(|_| ParseTimestampError::OutOfRange)
        }
    }
}

fn fraction(input: &mut &str) -> Result<u32, ParseTimestampError> {
    let Some(tail) = input.strip_prefix('.') else {
        return Ok(0);
    };
    let count = tail.bytes().take_while(u8::is_ascii_digit).count();
    let significant = count.min(9);
    let mut digits = &tail[..significant];
    let value = number::<u32>(&mut digits, significant).map_err(|_| {
        if tail.is_empty() {
            ParseTimestampError::TooShort
        } else {
            ParseTimestampError::Invalid
        }
    })?;
    *input = &tail[count..];
    Ok(value * 10_u32.pow(u32::try_from(9 - significant).expect("at most nine digits")))
}

const fn two_digits(a: u8, b: u8) -> Result<u8, ParseTimestampError> {
    if a.is_ascii_digit() && b.is_ascii_digit() {
        Ok((a - b'0') * 10 + (b - b'0'))
    } else {
        Err(ParseTimestampError::Invalid)
    }
}

fn read_offset(input: &str, relaxed: bool) -> Result<UtcOffset, ParseTimestampError> {
    use ParseTimestampError::{Invalid, OutOfRange, TooShort, Trailing};
    if relaxed && input.eq_ignore_ascii_case("UTC") {
        return Ok(UtcOffset::UTC);
    }
    let mut chars = input.chars();
    let sign = match chars.next().ok_or(TooShort)? {
        'z' | 'Z' if chars.as_str().is_empty() => return Ok(UtcOffset::UTC),
        'z' | 'Z' => return Err(Trailing),
        '+' => 1,
        '-' | '−' => -1,
        _ => return Err(Invalid),
    };
    let mut rest = chars.as_str();
    let hours = offset_pair(&mut rest)?;
    rest = if relaxed {
        rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace())
    } else {
        rest.strip_prefix(':')
            .ok_or(if rest.is_empty() { TooShort } else { Invalid })?
    };
    let minutes = offset_pair(&mut rest)?;
    if !rest.is_empty() {
        return Err(Trailing);
    }
    UtcOffset::from_whole_seconds(sign * (i32::from(hours) * 3600 + i32::from(minutes) * 60))
        .ok()
        .filter(|_| hours < 24 && minutes < 60)
        .ok_or(OutOfRange)
}

fn offset_pair(input: &mut &str) -> Result<u8, ParseTimestampError> {
    let [a, b, ..] = input.as_bytes() else {
        return Err(ParseTimestampError::TooShort);
    };
    let value = two_digits(*a, *b)?;
    *input = &input[2..];
    Ok(value)
}
