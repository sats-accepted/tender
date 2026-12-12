//! Spec 01, The API: a time as an RFC 3339 string in UTC.

use std::fmt;
use std::time::Duration;

/// `since_epoch`, a time since the Unix epoch, as `YYYY-MM-DDTHH:MM:SSZ`, to the second.
pub fn rfc3339(since_epoch: Duration) -> String {
    let secs = since_epoch.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// Text that is not a time [`rfc3339`] could have written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotRfc3339 {
    /// In the form, with a year before the Unix epoch's, 1970.
    BeforeEpoch(String),
    /// In the form, but no real date or time, such as `2026-02-29`, or a leap second, which
    /// [`rfc3339`] never writes.
    NoSuchTime(String),
    /// Not `YYYY-MM-DDTHH:MM:SSZ`.
    NotTheForm(String),
}

impl fmt::Display for NotRfc3339 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BeforeEpoch(text) => write!(f, "{text:?} is before the Unix epoch"),
            Self::NoSuchTime(text) => write!(f, "{text:?} names no real date and time"),
            Self::NotTheForm(text) => write!(f, "{text:?} is not a time as YYYY-MM-DDTHH:MM:SSZ"),
        }
    }
}

impl std::error::Error for NotRfc3339 {}

/// The time since the Unix epoch that `text`, in [`rfc3339`]'s form, names.
///
/// # Errors
///
/// `text` is in another form, names a date or time that does not exist, or one before the
/// epoch.
pub fn parse_rfc3339(text: &str) -> Result<Duration, NotRfc3339> {
    let bytes = text.as_bytes();
    let separators = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b':'),
        (16, b':'),
        (19, b'Z'),
    ];
    if bytes.len() != 20
        || separators
            .iter()
            .any(|&(at, byte)| bytes.get(at) != Some(&byte))
    {
        return Err(NotRfc3339::NotTheForm(text.to_string()));
    }
    let number = |from: usize, to: usize| {
        text.get(from..to)
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
            .ok_or_else(|| NotRfc3339::NotTheForm(text.to_string()))
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    // A day of at least 1 keeps the day count's unsigned arithmetic from underflowing; the
    // round trip below refuses what the ranges let past.
    let clock = hour <= 23 && minute <= 59 && second <= 59;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !clock {
        return Err(NotRfc3339::NoSuchTime(text.to_string()));
    }
    if year < 1970 {
        return Err(NotRfc3339::BeforeEpoch(text.to_string()));
    }
    let days = days_from_civil(year, month, day);
    // A day past its month's end lands in the next one, so only a real date comes back.
    if civil(days) != (year, month, day) {
        return Err(NotRfc3339::NoSuchTime(text.to_string()));
    }
    Ok(Duration::from_secs(
        days * 86_400 + hour * 3_600 + minute * 60 + second,
    ))
}

/// The days from 1970-01-01 to a proleptic Gregorian date in or after 1970, by Howard
/// Hinnant's `days_from_civil`, the inverse of [`civil`].
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let yoe = year - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The proleptic Gregorian date `days` after 1970-01-01, by Howard Hinnant's
/// `civil_from_days` ("chrono-Compatible Low-Level Date Algorithms").
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn at(secs: u64) -> String {
        rfc3339(Duration::from_secs(secs))
    }

    #[test]
    fn the_epoch_is_its_first_second() {
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn a_time_is_its_utc_date_and_time_to_the_second() {
        assert_eq!(at(1_795_000_000), "2026-11-18T11:06:40Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(4_107_542_399), "2100-02-28T23:59:59Z");
        assert_eq!(at(4_107_542_400), "2100-03-01T00:00:00Z");
    }

    #[test]
    fn a_time_parses_back_to_the_second_it_was_written_from() {
        for secs in [0, 951_782_400, 1_795_000_000, 4_107_542_399, 4_107_542_400] {
            assert_eq!(parse_rfc3339(&at(secs)), Ok(Duration::from_secs(secs)));
        }
    }

    #[test]
    fn a_time_in_another_form_is_refused_as_such() {
        for refused in [
            "",
            "2026-11-18 11:06:40Z",
            "2026-11-18T11:06:40",
            "2026-11-18T11:06:40+00:00",
            "2026-11-18T11:06:40.5Z",
            "+026-11-18T11:06:40Z",
            "2026-1a-18T11:06:40Z",
        ] {
            assert_eq!(
                parse_rfc3339(refused),
                Err(NotRfc3339::NotTheForm(refused.to_string())),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_time_on_no_real_date_or_clock_is_refused_as_such() {
        for refused in [
            "2026-13-01T00:00:00Z",
            "2026-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-11-00T00:00:00Z",
            "2026-03-00T00:00:00Z",
            "1970-01-00T00:00:00Z",
            "2026-01-32T00:00:00Z",
            "2026-11-18T24:00:00Z",
            "2026-11-18T11:60:00Z",
            "2026-11-18T11:06:60Z",
        ] {
            assert_eq!(
                parse_rfc3339(refused),
                Err(NotRfc3339::NoSuchTime(refused.to_string())),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_time_before_the_epoch_is_refused_as_such() {
        let refused = "1969-12-31T23:59:59Z";
        assert_eq!(
            parse_rfc3339(refused),
            Err(NotRfc3339::BeforeEpoch(refused.to_string()))
        );
    }

    /// 9999-12-31T23:59:59Z, the last second with a four-digit year.
    const LAST_SECOND: u64 = 253_402_300_799;

    fn days_in(year: u64, month: u64) -> u64 {
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }

    proptest! {
        #[test]
        fn every_second_with_a_four_digit_year_parses_back_from_its_text(secs in 0..=LAST_SECOND) {
            prop_assert_eq!(parse_rfc3339(&at(secs)), Ok(Duration::from_secs(secs)));
        }

        #[test]
        fn any_second_writes_without_panicking(secs: u64) {
            prop_assert!(at(secs).ends_with('Z'));
        }

        #[test]
        fn a_time_in_the_form_parses_only_when_real_and_after_the_epoch(
            date in (prop_oneof![1_960..=1_980_u64, 0..=9_999_u64], 0..=13_u64, 0..=32_u64),
            clock in (0..=24_u64, 0..=60_u64, 0..=60_u64),
        ) {
            let ((year, month, day), (hour, minute, second)) = (date, clock);
            let text = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z");
            let real = (1..=12).contains(&month)
                && (1..=days_in(year, month)).contains(&day)
                && hour <= 23
                && minute <= 59
                && second <= 59;
            match parse_rfc3339(&text) {
                Err(NotRfc3339::BeforeEpoch(_)) => prop_assert!(year < 1970),
                Err(NotRfc3339::NoSuchTime(_)) => prop_assert!(!real),
                Err(NotRfc3339::NotTheForm(_)) => prop_assert!(false, "{text} is in the form"),
                Ok(time) => {
                    prop_assert!(real && year >= 1970);
                    prop_assert_eq!(rfc3339(time), text);
                }
            }
        }

        #[test]
        fn a_character_past_ascii_in_a_digits_place_is_not_the_form(
            secs in 0..=LAST_SECOND,
            at_digit in proptest::sample::select(vec![0_usize, 1, 2, 5, 8, 11, 14, 17]),
        ) {
            let written = at(secs);
            let text = [written.get(..at_digit).unwrap(), "é", written.get(at_digit + 2..).unwrap()]
                .concat();
            prop_assert_eq!(parse_rfc3339(&text), Err(NotRfc3339::NotTheForm(text.clone())));
        }

        #[test]
        fn any_text_parses_or_is_refused_without_panicking(text in ".{0,24}") {
            if let Ok(time) = parse_rfc3339(&text) {
                prop_assert_eq!(rfc3339(time), text);
            }
        }
    }
}
