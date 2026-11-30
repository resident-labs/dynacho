use crate::models::ContextConfig;

pub(crate) fn format_time_line(now_secs: i64, config: &ContextConfig) -> String {
    let bucket_secs = i64::from(config.time_bucket_minutes.max(1)) * 60;
    let bucketed = now_secs.div_euclid(bucket_secs) * bucket_secs;
    let (year, month, day, utc_hour, utc_min) = unix_to_utc(bucketed);
    let owner_secs = bucketed + i64::from(config.owner_utc_offset_minutes) * 60;
    let (_, _, _, owner_hour, owner_min) = unix_to_utc(owner_secs);
    format!(
        "Current time: {year:04}-{month:02}-{day:02} {utc_hour:02}:{utc_min:02} UTC \
         ({owner_hour:02}:{owner_min:02} owner time)."
    )
}

fn unix_to_utc(secs: i64) -> (i64, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3_600) as u32;
    let minute = ((secs_of_day % 3_600) / 60) as u32;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, minute)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}
