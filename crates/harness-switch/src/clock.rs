use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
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

/// Unix seconds of a UTC timestamp such as `2026-12-16T13:31:04Z`, with optional fractional seconds.
pub fn parse_rfc3339_utc(text: &str) -> Option<i64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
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
    fn utc_timestamps_parse_back() {
        assert_eq!(
            parse_rfc3339_utc("2026-12-08T05:00:00Z"),
            Some(1_796_706_000)
        );
        assert_eq!(
            parse_rfc3339_utc("2026-12-08T05:00:00.250Z"),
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
