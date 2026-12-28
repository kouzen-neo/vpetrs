//! Seasonal items: foods that are only sold around a holiday (`Photo.UnlockCondition`).

use serde::{Deserialize, Serialize};

/// Days a seasonal food stays in the store, counted from the holiday itself.
const SEASON_DAYS: i64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Holiday {
    NewYear,
    SpringFestival,
    DragonBoat,
    Qixi,
    MidAutumn,
    Christmas,
}

type MonthDay = (u32, u32);

/// Gregorian dates of the lunar holidays: Spring Festival, Dragon Boat, Qixi, Mid-Autumn.
#[rustfmt::skip]
const LUNAR: [(i64, MonthDay, MonthDay, MonthDay, MonthDay); 27] = [
    (2024, (2, 10), (6, 10), (8, 10), (9, 17)),
    (2025, (1, 29), (5, 31), (8, 29), (10, 6)),
    (2026, (2, 17), (6, 19), (8, 19), (9, 25)),
    (2027, (2, 6), (6, 9), (8, 8), (9, 15)),
    (2028, (1, 26), (5, 28), (8, 26), (10, 3)),
    (2029, (2, 13), (6, 16), (8, 16), (9, 22)),
    (2030, (2, 3), (6, 5), (8, 5), (9, 12)),
    (2031, (1, 23), (6, 24), (8, 24), (10, 1)),
    (2032, (2, 11), (6, 12), (8, 12), (9, 19)),
    (2033, (1, 31), (6, 1), (8, 1), (9, 8)),
    (2034, (2, 19), (6, 20), (8, 20), (9, 27)),
    (2035, (2, 8), (6, 10), (8, 10), (9, 16)),
    (2036, (1, 28), (5, 30), (8, 28), (10, 4)),
    (2037, (2, 15), (6, 18), (8, 17), (9, 24)),
    (2038, (2, 4), (6, 7), (8, 7), (9, 13)),
    (2039, (1, 24), (5, 27), (8, 26), (10, 2)),
    (2040, (2, 12), (6, 14), (8, 14), (9, 20)),
    (2041, (2, 1), (6, 3), (8, 3), (9, 10)),
    (2042, (1, 22), (6, 22), (8, 22), (9, 28)),
    (2043, (2, 10), (6, 11), (8, 11), (9, 17)),
    (2044, (1, 30), (5, 31), (7, 31), (10, 5)),
    (2045, (2, 17), (6, 19), (8, 19), (9, 25)),
    (2046, (2, 6), (6, 8), (8, 8), (9, 15)),
    (2047, (1, 26), (5, 29), (8, 27), (10, 4)),
    (2048, (2, 14), (6, 15), (8, 16), (9, 22)),
    (2049, (2, 2), (6, 4), (8, 5), (9, 11)),
    (2050, (1, 23), (6, 23), (8, 23), (9, 30)),
];

impl Holiday {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "new_years_day" => Some(Self::NewYear),
            "spring_festival" => Some(Self::SpringFestival),
            "dragon_boat_festival" => Some(Self::DragonBoat),
            "qixi_festival" => Some(Self::Qixi),
            "mid_autumn_festival" => Some(Self::MidAutumn),
            "christmas" => Some(Self::Christmas),
            _ => None,
        }
    }

    pub(crate) fn date_in(self, year: i64) -> Option<MonthDay> {
        let lunar = || LUNAR.iter().find(|row| row.0 == year);
        match self {
            Self::NewYear => Some((1, 1)),
            Self::Christmas => Some((12, 25)),
            Self::SpringFestival => lunar().map(|r| r.1),
            Self::DragonBoat => lunar().map(|r| r.2),
            Self::Qixi => lunar().map(|r| r.3),
            Self::MidAutumn => lunar().map(|r| r.4),
        }
    }

    /// Whether `now_unix` lies in the 30 days that start with this holiday.
    #[must_use]
    pub fn in_season(self, now_unix: i64) -> bool {
        let today = now_unix.div_euclid(86_400);
        let (year, ..) = civil_from_days(today);
        // Last year's holiday can still be in season, e.g. Christmas in January.
        [year, year - 1].into_iter().any(|y| {
            self.date_in(y).is_some_and(|(month, day)| {
                (0..SEASON_DAYS).contains(&(today - days_from_civil(y, month, day)))
            })
        })
    }
}

/// Days since 1970-01-01 of a Gregorian date.
#[must_use]
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Gregorian `(year, month, day)` of a day count since 1970-01-01.
#[must_use]
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(year: i64, month: u32, day: u32) -> i64 {
        days_from_civil(year, month, day) * 86_400 + 43_200
    }

    #[test]
    fn seasons_start_on_the_holiday_and_cross_the_year() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        for days in [-1, 0, 59, 11_016, 20_812, 30_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        let xmas = Holiday::parse("Christmas").unwrap();
        assert!(!xmas.in_season(unix(2026, 12, 24)));
        assert!(xmas.in_season(unix(2026, 12, 25)));
        assert!(xmas.in_season(unix(2027, 1, 23)));
        assert!(!xmas.in_season(unix(2027, 1, 24)));
        let spring = Holiday::parse("Spring_Festival").unwrap();
        assert!(!spring.in_season(unix(2027, 2, 5)));
        assert!(spring.in_season(unix(2027, 2, 6)));
        assert!(!spring.in_season(unix(2060, 2, 6)));
    }
}
