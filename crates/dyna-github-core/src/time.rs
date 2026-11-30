pub const SECOND_MS: i64 = 1_000;
pub const MINUTE_MS: i64 = 60 * SECOND_MS;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const OWN_WAKE_GAP_MS: i64 = 10 * MINUTE_MS;
pub const FEED_OVERLAP_MS: i64 = 2 * MINUTE_MS;
pub const MENTION_GAP_MS: i64 = 15 * SECOND_MS;
pub const CI_GRACE_MS: i64 = 10 * MINUTE_MS;
pub const POLL_EVERY_MS: i64 = MINUTE_MS;
pub const LOW_QUOTA_WAIT_MS: i64 = 10 * MINUTE_MS;
pub const GHOST_SUITE_AGE_MS: i64 = 10 * MINUTE_MS;

pub fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = input.get(0..4)?.parse().ok()?;
    let month: u32 = input.get(5..7)?.parse().ok()?;
    let day: u32 = input.get(8..10)?.parse().ok()?;
    let hour: i64 = input.get(11..13)?.parse().ok()?;
    let minute: i64 = input.get(14..16)?.parse().ok()?;
    let second: i64 = input.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let (frac_ms, tz_start) = parse_frac_ms(input, 19)?;
    let offset_secs = parse_tz_offset_secs(input.get(tz_start..)?)?;
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_secs;
    Some(secs * 1_000 + frac_ms)
}

fn parse_frac_ms(input: &str, start: usize) -> Option<(i64, usize)> {
    let rest = input.as_bytes().get(start..)?;
    if rest.first() != Some(&b'.') {
        return Some((0, start));
    }
    let mut idx = 1;
    while idx < rest.len() && rest[idx].is_ascii_digit() {
        idx += 1;
    }
    if idx == 1 {
        return None;
    }
    let digits = input.get(start + 1..start + idx)?;
    let mut ms = 0i64;
    let mut scale = 100i64;
    for ch in digits.bytes().take(3) {
        ms += i64::from(ch - b'0') * scale;
        scale /= 10;
    }
    Some((ms, start + idx))
}

fn parse_tz_offset_secs(tz: &str) -> Option<i64> {
    if tz == "Z" || tz == "z" {
        return Some(0);
    }
    let bytes = tz.as_bytes();
    if bytes.len() != 6 || bytes[3] != b':' {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let hh: i64 = tz.get(1..3)?.parse().ok()?;
    let mm: i64 = tz.get(4..6)?.parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3_600 + mm * 60))
}

pub fn format_rfc3339_ms(ms: i64) -> String {
    let total_secs = ms.div_euclid(1_000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub fn ymd_ms(year: i64, month: u32, day: u32, hour: i64, minute: i64) -> i64 {
    let days = days_from_civil(year, month, day);
    (days * 86_400 + hour * 3_600 + minute * 60) * 1_000
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}
