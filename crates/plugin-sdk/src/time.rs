//! Times as payment channels write them: RFC 3339 with an offset (`2026-12-08T10:30:00+08:00`,
//! WeChat Pay) and `yyyy-MM-dd HH:mm:ss` in a fixed zone (`2026-12-08 10:30:00`, Alipay, in
//! China's time). All in UNIX seconds; no leap seconds, as UNIX time has none.

/// China's offset from UTC, `+08:00`, in seconds.
pub const CHINA: i32 = 8 * 3600;

/// `secs` as RFC 3339 at `offset` seconds east of UTC: `2026-12-08T10:30:00+08:00`, or
/// `...Z` at offset 0.
pub fn format_rfc3339(secs: i64, offset: i32) -> String {
    let (date, time) = parts(secs + i64::from(offset));
    let zone = if offset == 0 {
        "Z".to_owned()
    } else {
        let sign = if offset < 0 { '-' } else { '+' };
        let abs = offset.unsigned_abs();
        format!("{sign}{:02}:{:02}", abs / 3600, abs % 3600 / 60)
    };
    format!("{date}T{time}{zone}")
}

/// `secs` as `yyyy-MM-dd HH:mm:ss` at `offset` seconds east of UTC.
pub fn format_plain(secs: i64, offset: i32) -> String {
    let (date, time) = parts(secs + i64::from(offset));
    format!("{date} {time}")
}

/// An RFC 3339 time (`2026-12-08T10:30:00+08:00`, `2026-12-08T02:30:00.5Z`) in UNIX seconds;
/// fractions of a second are dropped.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let (date, rest) = text.split_once(['T', 't'])?;
    let days = days_of(date)?;
    let time = rest.get(..8)?;
    let mut zone = &rest[8..];
    if let Some(fraction) = zone.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        zone = &fraction[digits..];
    }
    let offset = match zone {
        "Z" | "z" => 0,
        _ => {
            let sign = match zone.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (hours, minutes) = zone[1..].split_once(':')?;
            if hours.len() != 2 || minutes.len() != 2 {
                return None;
            }
            sign * (number(hours, 23)? * 3600 + number(minutes, 59)? * 60)
        }
    };
    Some(days * 86_400 + seconds_of(time)? - offset)
}

/// A `yyyy-MM-dd HH:mm:ss` time at `offset` seconds east of UTC, in UNIX seconds.
pub fn parse_plain(text: &str, offset: i32) -> Option<i64> {
    let (date, time) = text.split_once(' ')?;
    if time.len() != 8 {
        return None;
    }
    Some(days_of(date)? * 86_400 + seconds_of(time)? - i64::from(offset))
}

/// `yyyy-MM-dd` and `HH:mm:ss` of local seconds.
fn parts(local: i64) -> (String, String) {
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let (year, month, day) = civil(days);
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!(
            "{:02}:{:02}:{:02}",
            secs / 3600,
            secs % 3600 / 60,
            secs % 60
        ),
    )
}

/// The days since 1970-01-01 of `yyyy-MM-dd`.
fn days_of(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return None;
    }
    let year = number(year, 9999)?;
    let month = number(month, 12)?;
    let day = number(day, 31)?;
    if month == 0 || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

/// The seconds of the day of `HH:mm:ss`.
fn seconds_of(time: &str) -> Option<i64> {
    let bytes = time.as_bytes();
    if bytes.len() != 8 || bytes[2] != b':' || bytes[5] != b':' {
        return None;
    }
    Some(number(&time[0..2], 23)? * 3600 + number(&time[3..5], 59)? * 60 + number(&time[6..8], 59)?)
}

/// `text`, all digits, if it is at most `max`.
fn number(text: &str, max: i64) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|value| *value <= max)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a date of the proleptic Gregorian calendar (H. Hinnant's
/// algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day since 1970-01-01.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_format_and_parse() {
        // 2026-12-08T02:30:00Z
        let secs = 1_796_697_000;
        assert_eq!(format_rfc3339(secs, 0), "2026-12-08T02:30:00Z");
        assert_eq!(format_rfc3339(secs, CHINA), "2026-12-08T10:30:00+08:00");
        assert_eq!(format_rfc3339(secs, -5 * 3600), "2026-12-07T21:30:00-05:00");
        assert_eq!(format_plain(secs, CHINA), "2026-12-08 10:30:00");
        assert_eq!(parse_rfc3339("2026-12-08T10:30:00+08:00"), Some(secs));
        assert_eq!(parse_rfc3339("2026-12-08T02:30:00.123Z"), Some(secs));
        assert_eq!(parse_rfc3339("2026-12-07T21:30:00-05:00"), Some(secs));
        assert_eq!(parse_plain("2026-12-08 10:30:00", CHINA), Some(secs));
        assert_eq!(format_plain(0, 0), "1970-01-01 00:00:00");
        assert_eq!(parse_rfc3339("2024-02-29T00:00:00Z"), Some(1_709_164_800));
        for bad in [
            "",
            "2026-12-08",
            "2026-12-08T10:30:00",
            "2026-13-08T10:30:00Z",
            "2026-02-30T10:30:00Z",
            "2026-12-08T24:00:00Z",
            "2026-12-08T10:30:00+8:00",
            "2026-12-08T10:30:00.Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
        assert_eq!(parse_plain("2026-12-08T10:30:00", CHINA), None);
    }
}
