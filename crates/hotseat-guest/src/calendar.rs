//! The proleptic Gregorian calendar in UTC, the one place the guest does
//! date math: the taskbar clock and its calendar, Files' dates, the
//! Trash's deletion dates and screenshots' names.

use std::time::{SystemTime, UNIX_EPOCH};

/// The months' names, January first.
pub const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The weekdays' names, Monday first.
pub const WEEKDAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

const SECONDS_PER_DAY: i64 = 86_400;

/// The date `days` after 1 January 1970, as year, month and day (Howard
/// Hinnant's `civil_from_days`).
#[must_use]
pub const fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// The days from 1 January 1970 to `year`-`month`-`day`, the inverse of
/// [`civil_from_days`] (Howard Hinnant's `days_from_civil`).
#[must_use]
pub const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 {
        year.saturating_sub(1)
    } else {
        year
    };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted_month = month.saturating_add(9).rem_euclid(12);
    let day_of_year = ((153 * shifted_month + 2) / 5).saturating_add(day.saturating_sub(1));
    let day_of_era =
        (year_of_era * 365 + year_of_era / 4 - year_of_era / 100).saturating_add(day_of_year);
    era.saturating_mul(146_097)
        .saturating_add(day_of_era)
        .saturating_sub(719_468)
}

/// The weekday of the day `days` after 1 January 1970, a Thursday, from
/// 0 for Monday to 6 for Sunday.
#[must_use]
pub const fn weekday(days: i64) -> usize {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "in 0..7"
    )]
    let day = days_since_monday(days) as usize;
    day
}

/// [`weekday`], as days to step back to that week's Monday.
const fn days_since_monday(days: i64) -> i64 {
    (days.rem_euclid(7) + 3) % 7
}

/// The name of `month`, from 1 for January.
#[must_use]
pub fn month_name(month: i64) -> &'static str {
    month
        .checked_sub(1)
        .and_then(|index| usize::try_from(index).ok())
        .and_then(|index| MONTH_NAMES.get(index))
        .copied()
        .unwrap_or_default()
}

/// The days since 1970 began at `time`, in UTC, and the seconds into the
/// last of them; times before 1970 count as its start.
#[must_use]
pub fn day_and_second(time: SystemTime) -> (i64, i64) {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    });
    (
        seconds.div_euclid(SECONDS_PER_DAY),
        seconds.rem_euclid(SECONDS_PER_DAY),
    )
}

/// `time` in UTC as `2026-12-11` and `14`, `05`, `09`: its date, and its
/// hours, minutes and seconds two digits each.
#[must_use]
pub fn utc_stamp(time: SystemTime) -> (String, [String; 3]) {
    let (days, second) = day_and_second(time);
    let (year, month, day) = civil_from_days(days);
    (
        format!("{year:04}-{month:02}-{day:02}"),
        [second / 3600, second / 60 % 60, second % 60].map(|part| format!("{part:02}")),
    )
}

/// A month of the calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Month {
    /// The year.
    pub year: i64,
    /// From 1 for January to 12.
    pub month: i64,
}

impl Month {
    /// The days a month's grid shows: six weeks, Monday first.
    pub const GRID_DAYS: usize = 42;

    /// The month the day `days` after 1 January 1970 is in.
    #[must_use]
    pub const fn of(days: i64) -> Self {
        let (year, month, _) = civil_from_days(days);
        Self { year, month }
    }

    /// The month before.
    #[must_use]
    pub const fn previous(self) -> Self {
        if self.month <= 1 {
            Self {
                year: self.year.saturating_sub(1),
                month: 12,
            }
        } else {
            Self {
                year: self.year,
                month: self.month.saturating_sub(1),
            }
        }
    }

    /// The month after.
    #[must_use]
    pub const fn next(self) -> Self {
        if self.month >= 12 {
            Self {
                year: self.year.saturating_add(1),
                month: 1,
            }
        } else {
            Self {
                year: self.year,
                month: self.month.saturating_add(1),
            }
        }
    }

    /// Its name and year, such as `December 2026`.
    #[must_use]
    pub fn label(self) -> String {
        format!("{} {}", month_name(self.month), self.year)
    }

    /// Whether the day `days` after 1 January 1970 is in it.
    #[must_use]
    pub const fn contains(self, days: i64) -> bool {
        let (year, month, _) = civil_from_days(days);
        year == self.year && month == self.month
    }

    /// The days its grid shows, by their days after 1 January 1970, week
    /// by week from the Monday on or before its first day: the ends of the
    /// months either side fill the first and last weeks.
    #[must_use]
    pub fn grid(self) -> [i64; Self::GRID_DAYS] {
        let first = days_from_civil(self.year, self.month, 1);
        let start = first.saturating_sub(days_since_monday(first));
        std::array::from_fn(|cell| start.saturating_add(i64::try_from(cell).unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn day(year: i64, month: i64, day: i64) -> i64 {
        days_from_civil(year, month, day)
    }

    #[test]
    fn days_and_dates_turn_into_each_other_across_eras_and_leap_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        for date in [
            (2000, 2, 29),
            (2024, 2, 29),
            (2026, 2, 28),
            (2026, 3, 1),
            (2026, 12, 11),
            (1969, 12, 31),
            (1600, 3, 1),
            (2400, 2, 29),
        ] {
            assert_eq!(civil_from_days(day(date.0, date.1, date.2)), date);
        }
        assert_eq!(
            day(2026, 3, 1) - day(2026, 2, 28),
            1,
            "2026 has no leap day"
        );
        assert_eq!(day(2024, 3, 1) - day(2024, 2, 28), 2);
        assert_eq!(day(2000, 3, 1) - day(2000, 2, 28), 2, "2000 does");
        assert_eq!(day(1900, 3, 1) - day(1900, 2, 28), 1, "1900 doesn't");
    }

    #[test]
    fn weekdays_start_on_monday() {
        assert_eq!(WEEKDAY_NAMES[weekday(0)], "Thursday");
        assert_eq!(WEEKDAY_NAMES[weekday(day(2026, 12, 11))], "Friday");
        assert_eq!(WEEKDAY_NAMES[weekday(day(2026, 12, 14))], "Monday");
        assert_eq!(WEEKDAY_NAMES[weekday(-1)], "Wednesday");
    }

    #[test]
    fn a_months_grid_is_six_weeks_from_the_monday_on_or_before_its_first() {
        // 1 December 2026 is a Tuesday: the grid starts on 30 November.
        let december = Month::of(day(2026, 12, 11));
        assert_eq!(
            december,
            Month {
                year: 2026,
                month: 12
            }
        );
        assert_eq!(december.label(), "December 2026");
        let grid = december.grid();
        assert_eq!(civil_from_days(grid[0]), (2026, 11, 30));
        assert_eq!(civil_from_days(grid[1]), (2026, 12, 1));
        assert_eq!(civil_from_days(grid[41]), (2027, 1, 10));
        assert!(grid.chunks(7).all(|week| weekday(week[0]) == 0));
        assert_eq!(
            grid.iter().filter(|&&cell| december.contains(cell)).count(),
            31
        );

        // February 2026 starts on a Sunday and has 28 days; 2024's and
        // 2000's have 29.
        let february = Month {
            year: 2026,
            month: 2,
        };
        assert_eq!(civil_from_days(february.grid()[0]), (2026, 1, 26));
        assert_eq!(civil_from_days(february.grid()[6]), (2026, 2, 1));
        for (year, days) in [(2026, 28), (2024, 29), (2000, 29)] {
            let month = Month { year, month: 2 };
            let shown = month
                .grid()
                .iter()
                .filter(|&&cell| month.contains(cell))
                .count();
            assert_eq!(shown, days, "{year}");
        }
        // A month starting on a Monday starts its grid.
        let june = Month {
            year: 2026,
            month: 6,
        };
        assert_eq!(civil_from_days(june.grid()[0]), (2026, 6, 1));
    }

    #[test]
    fn months_step_across_the_year() {
        let december = Month {
            year: 2026,
            month: 12,
        };
        let january = Month {
            year: 2027,
            month: 1,
        };
        assert_eq!(december.next(), january);
        assert_eq!(january.previous(), december);
        assert_eq!(
            Month {
                year: 2026,
                month: 5
            }
            .next()
            .label(),
            "June 2026"
        );
        assert_eq!(month_name(0), "");
        assert_eq!(month_name(13), "");
    }

    #[test]
    fn utc_stamps_name_the_date_and_time() {
        let time = UNIX_EPOCH + Duration::from_secs(1_796_997_909);
        let (date, [hours, minutes, seconds]) = utc_stamp(time);
        assert_eq!(
            format!("{date} {hours}:{minutes}:{seconds}"),
            "2026-12-11 14:05:09"
        );
        assert_eq!(day_and_second(UNIX_EPOCH - Duration::from_secs(5)), (0, 0));
    }

    #[test]
    fn extreme_inputs_never_overflow() {
        assert_eq!(weekday(i64::MAX), 3);
        assert_eq!(weekday(i64::MIN), 2);
        assert_eq!(month_name(i64::MIN), "");
        assert_eq!(month_name(i64::MAX), "");
        let min_month = Month {
            year: i64::MIN,
            month: 1,
        };
        assert_eq!(
            min_month.previous(),
            Month {
                year: i64::MIN,
                month: 12
            }
        );
        let max_month = Month {
            year: i64::MAX,
            month: 12,
        };
        assert_eq!(
            max_month.next(),
            Month {
                year: i64::MAX,
                month: 1
            }
        );
        let _ = days_from_civil(i64::MIN, 1, i64::MIN);
        let _ = days_from_civil(i64::MAX, 12, i64::MAX);
        let _ = min_month.grid();
        let _ = max_month.grid();
    }
}
