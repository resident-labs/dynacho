const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

pub(crate) const WARN_BEFORE_END: i64 = 3 * DAY;

fn span(secs: i64) -> String {
    let (count, unit) = if secs >= DAY {
        (secs / DAY, "day")
    } else if secs >= HOUR {
        (secs / HOUR, "hour")
    } else {
        ((secs / MINUTE).max(1), "minute")
    };
    if count == 1 {
        format!("1 {unit}")
    } else {
        format!("{count} {unit}s")
    }
}

pub(crate) fn ago(now: i64, then: i64) -> String {
    let secs = now.saturating_sub(then);
    if secs < MINUTE {
        return "just now".to_owned();
    }
    format!("{} ago", span(secs))
}

pub(crate) fn left(now: i64, until: i64) -> String {
    span(until.saturating_sub(now).max(0))
}
