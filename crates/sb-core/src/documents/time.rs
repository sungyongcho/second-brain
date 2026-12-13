//! Written dates and timestamps (`verified`, YAML timestamps).

use std::fmt;
use std::sync::LazyLock;

use regex::Regex;

/// A calendar date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

/// A date and time, with an optional UTC offset in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DateTime {
    pub date: Date,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub microsecond: u32,
    pub offset: Option<i32>,
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

impl Date {
    /// The UTC day of a UNIX timestamp in seconds.
    pub fn utc(at: f64) -> Date {
        Self::from_days_since_epoch((at / 86_400.0).floor() as i64)
    }

    /// A valid date (years 1 to 9999).
    pub fn new(year: i32, month: u32, day: u32) -> Option<Date> {
        ((1..=9999).contains(&year)
            && (1..=12).contains(&month)
            && day >= 1
            && day <= days_in_month(year, month))
        .then_some(Date { year, month, day })
    }

    /// Days since 1970-01-01.
    pub fn days_since_epoch(&self) -> i64 {
        // Howard Hinnant's days_from_civil.
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// The date `days` after 1970-01-01 (Howard Hinnant's civil_from_days).
    pub fn from_days_since_epoch(days: i64) -> Date {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
        Date { year, month, day }
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl DateTime {
    /// Seconds since the UNIX epoch, reading a naive time as UTC.
    pub fn unix_seconds(&self) -> i64 {
        self.date.days_since_epoch() * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
            - i64::from(self.offset.unwrap_or(0))
    }
}

static DATE_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})$").expect("date regex"));
static TIMESTAMP_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([0-9]{4}-[0-9]{2}-[0-9]{2})T([0-9]{2}):([0-9]{2})(?::([0-9]{2})(\.[0-9]+)?)?(?:Z|([+-])([0-9]{2}):([0-9]{2}))$",
    )
    .expect("timestamp regex")
});

/// A date written `YYYY-MM-DD`.
pub fn parse_date(text: &str) -> Option<Date> {
    let c = DATE_TEXT.captures(text)?;
    Date::new(c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?)
}

/// A written time: a date `YYYY-MM-DD`, or an ISO 8601 timestamp `YYYY-MM-DDTHH:MM[:SS[.f]]`
/// with `Z` or an offset `+HH:MM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrittenTime {
    Date(Date),
    DateTime(DateTime),
}

/// Reads a written time; `None` when the text is neither form or names an impossible time.
pub fn written_time(text: &str) -> Option<WrittenTime> {
    if let Some(date) = parse_date(text) {
        return Some(WrittenTime::Date(date));
    }
    let c = TIMESTAMP_TEXT.captures(text)?;
    let date = parse_date(&c[1])?;
    let num = |i: usize| c.get(i).map(|m| m.as_str().parse::<u32>().unwrap_or(99));
    let (hour, minute) = (num(2)?, num(3)?);
    let second = num(4).unwrap_or(0);
    let (oh, om) = (num(7), num(8));
    if hour > 23 || minute > 59 || second > 59 || oh.unwrap_or(0) > 23 || om.unwrap_or(0) > 59 {
        return None;
    }
    let microsecond = c
        .get(5)
        .map(|m| {
            let mut digits: String = m.as_str()[1..].chars().take(6).collect();
            while digits.len() < 6 {
                digits.push('0');
            }
            digits.parse().unwrap_or(0)
        })
        .unwrap_or(0);
    let offset = match c.get(6) {
        Some(sign) => {
            let secs = (oh.unwrap_or(0) * 3600 + om.unwrap_or(0) * 60) as i32;
            Some(if sign.as_str() == "-" { -secs } else { secs })
        }
        None => Some(0),
    };
    Some(WrittenTime::DateTime(DateTime {
        date,
        hour,
        minute,
        second,
        microsecond,
        offset,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_times() {
        assert!(matches!(
            written_time("2026-02-28"),
            Some(WrittenTime::Date(_))
        ));
        assert!(written_time("2026-02-31").is_none());
        assert!(written_time("2026-01-02T03:04:05+01:00").is_some());
        assert!(written_time("2026-01-02T03:04Z").is_some());
        assert!(written_time("2026-01-02T03:04:05").is_none());
        assert!(written_time("2026-01-02T24:00Z").is_none());
        assert_eq!(Date::new(1970, 1, 2).unwrap().days_since_epoch(), 1);
    }
}
