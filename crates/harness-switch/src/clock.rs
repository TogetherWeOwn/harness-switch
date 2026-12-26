use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    now_ms() / 1000
}

/// In milliseconds.
pub fn now_ms() -> i64 {
    now_us() / 1000
}

/// In microseconds.
pub fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_micros()).ok())
        .unwrap_or(0)
}

/// UTC timestamp such as `2026-12-08T10:00:00Z`.
pub fn rfc3339(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let secs = unix_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

pub const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A wall-clock reading, to the minute.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Civil {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub hour: i64,
    pub minute: i64,
}

impl Civil {
    pub fn at(unix_seconds: i64) -> Self {
        let (year, month, day) = civil_from_days(unix_seconds.div_euclid(86_400));
        let secs = unix_seconds.rem_euclid(86_400);
        Self {
            year,
            month,
            day,
            hour: secs / 3600,
            minute: secs % 3600 / 60,
        }
    }

    pub fn date(self) -> (i64, i64, i64) {
        (self.year, self.month, self.day)
    }

    pub fn month_name(self) -> &'static str {
        MONTHS[(self.month - 1).clamp(0, 11) as usize]
    }

    /// The hour on a 12-hour clock and whether it is after noon.
    pub fn hour12(self) -> (i64, bool) {
        ((self.hour + 11) % 12 + 1, self.hour >= 12)
    }
}

/// `until` and `now` rendered in the UTC offset, to the quarter hour, under which `utc` reads as a time `shows` accepts.
/// A CLI prints reset times in its own local zone; reading the offset back from its text means the wrapper never
/// looks up a time zone itself. A time with no date fits both +12:00 and -12:00 and the like; then every fitting
/// offset must render the same, as it does when `until` is also today.
pub fn render_in_zone_showing<T: PartialEq>(
    utc: i64,
    now: i64,
    until: i64,
    shows: impl Fn(Civil, Civil) -> bool,
    render: impl Fn(Civil, Civil) -> T,
) -> Option<T> {
    let mut renders = (-48..=56)
        .map(|quarter| quarter * 900)
        .filter(|offset| shows(Civil::at(utc + offset), Civil::at(now + offset)))
        .map(|offset| render(Civil::at(until + offset), Civil::at(now + offset)));
    let first = renders.next()?;
    renders.all(|other| other == first).then_some(first)
}

/// Unix seconds of a UTC timestamp such as `2026-12-16T13:31:04Z` or `2026-12-16T13:31:04+00:00`, with optional
/// fractional seconds.
pub fn parse_rfc3339_utc(text: &str) -> Option<i64> {
    let utc = text.strip_suffix('Z').or(text.strip_suffix("+00:00"))?;
    let (date, time) = utc.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let time = time.split('.').next()?;
    let mut time = time.splitn(3, ':').map(str::parse::<i64>);
    let (hour, minute, second) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    Some(unix_from_date(year, month, day) + hour * 3600 + minute * 60 + second)
}

/// Unix seconds at midnight UTC of a calendar date.
pub fn unix_from_date(year: i64, month: i64, day: i64) -> i64 {
    days_from_civil(year, month, day) * 86_400
}

// Howard Hinnant's days_from_civil, the inverse of `civil_from_days`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let mp = (month + 9) % 12;
    let day_of_year = (153 * mp + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

// Howard Hinnant's civil_from_days, shifted so the year starts on 1 March.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_796_706_000), "2026-12-08T05:00:00Z");
        assert_eq!(rfc3339(1_797_069_600), "2026-12-12T10:00:00Z");
    }

    #[test]
    fn a_local_reading_renders_in_its_own_offset() {
        let utc = 4_102_444_800;
        let shown = |local: Civil, _| {
            local.date() == (2099, 12, 31) && (local.hour, local.minute) == (19, 30)
        };
        let render = |local: Civil, _| (local.hour, local.minute);
        assert_eq!(
            render_in_zone_showing(utc, utc, utc + 900, shown, render),
            Some((19, 45))
        );
        assert_eq!(Civil::at(utc - 16_200).hour12(), (7, true));
        assert_eq!(Civil::at(utc).hour12(), (12, false));
        assert_eq!(
            render_in_zone_showing(utc, utc, utc, |_, _| false, render),
            None
        );
    }

    #[test]
    fn utc_timestamps_parse_back() {
        assert_eq!(
            parse_rfc3339_utc("2026-12-08T05:00:00Z"),
            Some(1_796_706_000)
        );
        assert_eq!(
            parse_rfc3339_utc("2026-12-08T05:00:00.250Z"),
            Some(1_796_706_000)
        );
        assert_eq!(
            parse_rfc3339_utc("2026-12-08T05:00:00+00:00"),
            Some(1_796_706_000)
        );
        assert_eq!(parse_rfc3339_utc("2026-12-08T05:00:00+01:00"), None);
        assert_eq!(parse_rfc3339_utc("soon"), None);
    }

    #[test]
    fn dates_round_trip_through_unix_seconds() {
        assert_eq!(unix_from_date(1970, 1, 1), 0);
        assert_eq!(unix_from_date(2000, 2, 29), 951_782_400);
        assert_eq!(
            rfc3339(unix_from_date(2026, 12, 20)),
            "2026-12-20T00:00:00Z"
        );
    }
}
