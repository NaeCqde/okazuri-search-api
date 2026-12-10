//! A time of day and a five-field schedule: when the newest works are read again (`[crawl] schedule`).
//!
//! Nothing here sends anything; the caller asks `Schedule::matches` whether the minute it is in is
//! the one the schedule names. The clock a schedule is read on is a fixed offset from UTC
//! (`utc_offset`, no daylight saving).

use crate::utils::Result;

/// The fields of a minute that a schedule is matched against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Minute {
    pub minute: u32,
    pub hour: u32,
    pub day: u32,
    pub month: u32,
    /// 0 is Sunday.
    pub weekday: u32,
}

impl Minute {
    /// The minute that contains `unix_seconds`, on a clock that is `offset_seconds` ahead of UTC.
    pub fn from_unix(unix_seconds: i64, offset_seconds: i64) -> Self {
        let local = unix_seconds + offset_seconds;
        let days = local.div_euclid(86_400);
        let seconds = local.rem_euclid(86_400);
        let (month, day) = month_and_day(days);

        Self {
            minute: (seconds / 60 % 60) as u32,
            hour: (seconds / 3600) as u32,
            day,
            month,
            // 1970-01-01 was a Thursday
            weekday: (days + 4).rem_euclid(7) as u32,
        }
    }
}

/// Month and day of the month of a day count from 1970-01-01 (the civil-from-days algorithm).
fn month_and_day(days: i64) -> (u32, u32) {
    let z = days + 719_468;
    // only the month and the day are wanted, so the era (and with it the year) is not needed
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };

    (month as u32, day as u32)
}

/// `+09:00`, `-05:30`, `+9`, `UTC` or `Z`, in seconds.
pub fn parse_utc_offset(text: &str) -> Result<i64> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("utc") || text.eq_ignore_ascii_case("z") {
        return Ok(0);
    }

    let error = || format!("utc_offset must look like +09:00, -05:30 or UTC, got {text:?}");
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'+') => (1, &text[1..]),
        Some(b'-') => (-1, &text[1..]),
        _ => return Err(error().into()),
    };
    let (hours, minutes) = rest.split_once(':').unwrap_or((rest, "0"));
    let hours: i64 = hours.parse().map_err(|_| error())?;
    let minutes: i64 = minutes.parse().map_err(|_| error())?;
    if !(0..=14).contains(&hours) || !(0..60).contains(&minutes) {
        return Err(error().into());
    }

    Ok(sign * (hours * 3600 + minutes * 60))
}

/// A five-field cron schedule: `minute hour day-of-month month day-of-week`.
///
/// Each field takes `*`, a number, a range (`1-5`), a step (`*/15`, `10-30/5`) and a comma
/// separated list of those. Months and weekdays can be written as names (`jan`, `mon`); the
/// weekday 7 is Sunday like 0. As in cron, when both the day of the month and the weekday are
/// restricted, a day that matches either of them runs the job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    any_day: bool,
    any_weekday: bool,
}

const MONTH_NAMES: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAY_NAMES: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Schedule {
    pub fn parse(text: &str) -> Result<Self> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(format!(
                "a schedule has five fields (minute hour day-of-month month day-of-week), got {text:?}"
            )
            .into());
        };

        let weekdays = parse_field(weekday, 0, 7, &WEEKDAY_NAMES, 0, "day-of-week")?;

        Ok(Self {
            minutes: parse_field(minute, 0, 59, &[], 0, "minute")?,
            hours: parse_field(hour, 0, 23, &[], 0, "hour")?,
            days: parse_field(day, 1, 31, &[], 0, "day-of-month")?,
            months: parse_field(month, 1, 12, &MONTH_NAMES, 1, "month")?,
            // 7 is Sunday
            weekdays: (weekdays | weekdays >> 7 & 1) & 0x7f,
            any_day: day.starts_with('*'),
            any_weekday: weekday.starts_with('*'),
        })
    }

    pub fn matches(&self, at: &Minute) -> bool {
        let day = self.days >> at.day & 1 == 1;
        let weekday = self.weekdays >> at.weekday & 1 == 1;
        let day_matches = match (self.any_day, self.any_weekday) {
            (false, false) => day || weekday,
            _ => day && weekday,
        };

        self.minutes >> at.minute & 1 == 1
            && self.hours >> at.hour & 1 == 1
            && self.months >> at.month & 1 == 1
            && day_matches
    }
}

/// One field as a bit set (bit `n` is the value `n`).
fn parse_field(text: &str, min: u32, max: u32, names: &[&str], names_from: u32, field: &str) -> Result<u64> {
    let error = |detail: &str| format!("schedule {field} {text:?}: {detail}");
    let value = |part: &str| -> Result<u32> {
        if let Some(index) = names.iter().position(|name| name.eq_ignore_ascii_case(part)) {
            return Ok(index as u32 + names_from);
        }
        let number: u32 = part.parse().map_err(|_| error(&format!("{part:?} is not a number")))?;
        if !(min..=max).contains(&number) {
            return Err(error(&format!("{number} is not in {min}..={max}")).into());
        }
        Ok(number)
    };

    let mut bits = 0u64;
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step.parse().map_err(|_| error(&format!("the step {step:?} is not a number")))?;
                if step == 0 {
                    return Err(error("the step is 0").into());
                }
                (range, Some(step))
            }
            None => (item, None),
        };

        let (from, to) = if range == "*" {
            (min, max)
        } else if let Some((from, to)) = range.split_once('-') {
            (value(from)?, value(to)?)
        } else {
            let from = value(range)?;
            // `5/10` runs from 5 to the end, as in Vixie cron
            (from, if step.is_some() { max } else { from })
        };
        if from > to {
            return Err(error(&format!("the range {from}-{to} runs backwards")).into());
        }

        let mut n = from;
        while n <= to {
            bits |= 1 << n;
            n += step.unwrap_or(1);
        }
    }

    Ok(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-10-28 (a Wednesday) 00:00 UTC
    const DAY: i64 = 1_793_145_600;

    fn at(unix: i64) -> Minute {
        Minute::from_unix(unix, 0)
    }

    fn matches(schedule: &str, minute: &Minute) -> bool {
        Schedule::parse(schedule).unwrap().matches(minute)
    }

    #[test]
    fn the_fields_of_a_minute() {
        assert_eq!(at(0), Minute { minute: 0, hour: 0, day: 1, month: 1, weekday: 4 });
        assert_eq!(at(DAY + 13 * 3600 + 45 * 60), Minute { minute: 45, hour: 13, day: 28, month: 10, weekday: 3 });
        // a leap day, and the day before the new year
        assert_eq!(at(1_709_208_000), Minute { minute: 0, hour: 12, day: 29, month: 2, weekday: 4 });
        assert_eq!(at(1_798_675_200 - 60), Minute { minute: 59, hour: 23, day: 30, month: 12, weekday: 3 });
        // before 1970
        assert_eq!(at(-60), Minute { minute: 59, hour: 23, day: 31, month: 12, weekday: 3 });
    }

    #[test]
    fn the_clock_can_be_ahead_of_utc() {
        // 15:00 UTC on the 27th is midnight on the 28th in Japan
        let jst = Minute::from_unix(DAY - 9 * 3600, 9 * 3600);
        assert_eq!((jst.hour, jst.minute, jst.day), (0, 0, 28));
        assert_eq!(parse_utc_offset("+09:00").unwrap(), 9 * 3600);
        assert_eq!(parse_utc_offset("+9").unwrap(), 9 * 3600);
        assert_eq!(parse_utc_offset("-05:30").unwrap(), -(5 * 3600 + 30 * 60));
        assert_eq!(parse_utc_offset("UTC").unwrap(), 0);
        assert!(parse_utc_offset("9").is_err());
        assert!(parse_utc_offset("+25:00").is_err());
        assert!(parse_utc_offset("+09:60").is_err());
    }

    #[test]
    fn stars_lists_ranges_and_steps() {
        let minute = at(DAY + 13 * 3600 + 45 * 60);
        assert!(matches("* * * * *", &minute));
        assert!(matches("45 13 * * *", &minute));
        assert!(!matches("44 13 * * *", &minute));
        assert!(matches("*/15 * * * *", &minute));
        assert!(!matches("*/10 * * * *", &minute));
        assert!(matches("0,45 12-14 * * *", &minute));
        assert!(matches("40-50/5 * * * *", &minute));
        assert!(!matches("40-50/10 * * * *", &minute));
        assert!(matches("5/20 * * * *", &minute), "5, 25, 45");
        assert!(matches("45 13 28 10 3", &minute));
    }

    #[test]
    fn names_and_the_two_ways_to_write_sunday() {
        let wednesday = at(DAY);
        assert!(matches("0 0 * oct wed", &wednesday));
        assert!(matches("0 0 * OCT WED", &wednesday));
        assert!(matches("0 0 * * mon-fri", &wednesday));
        assert!(!matches("0 0 * * sat,sun", &wednesday));

        let sunday = at(DAY + 4 * 86_400);
        assert_eq!(sunday.weekday, 0);
        assert!(matches("0 0 * * 0", &sunday));
        assert!(matches("0 0 * * 7", &sunday));
    }

    #[test]
    fn a_day_of_the_month_and_a_weekday_together_are_either() {
        // the 28th, or a Friday: a Wednesday the 28th is the first, a Wednesday the 21st is neither
        assert!(matches("0 0 28 * fri", &at(DAY)));
        assert!(!matches("0 0 21 * fri", &at(DAY)));
        assert!(matches("0 0 21 * wed", &at(DAY)));
        // only one of them restricted: that one has to match
        assert!(!matches("0 0 21 * *", &at(DAY)));
    }

    #[test]
    fn bad_schedules_are_errors() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "* * * foo *",
            "*/x * * * *",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad:?} should be an error");
        }
        let message = Schedule::parse("* 24 * * *").unwrap_err().to_string();
        assert!(message.contains("hour"), "{message}");
    }
}
