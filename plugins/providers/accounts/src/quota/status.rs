use dyna_accounts_contracts::{QuotaReading, QuotaWindow, WindowStatus};
use time::OffsetDateTime;

use super::REFUSAL_WINDOW_SECS;
use super::rank::window_counts;

const FIVE_HOUR_SECS: i64 = 18_000;
const WEEK_SECS: i64 = 604_800;
const MONTH_SECS: i64 = 2_592_000;

fn window_name(window_secs: i64) -> String {
    match window_secs {
        REFUSAL_WINDOW_SECS => "refused".to_owned(),
        FIVE_HOUR_SECS => "5-hour".to_owned(),
        WEEK_SECS => "weekly".to_owned(),
        MONTH_SECS => "monthly".to_owned(),
        secs => format!("{}h", secs / 3600),
    }
}

fn elapsed_percent(window: &QuotaWindow, now: i64) -> Option<f64> {
    let reset_at = window.reset_at?;
    if window.window_secs <= 0 {
        return None;
    }
    let remaining = reset_at.saturating_sub(now).clamp(0, window.window_secs);
    Some((window.window_secs - remaining) as f64 * 100.0 / window.window_secs as f64)
}

fn window_status(window: &QuotaWindow, now: i64) -> WindowStatus {
    WindowStatus {
        name: window_name(window.window_secs),
        model: window.model.clone(),
        used_percent: window.used_percent,
        elapsed_percent: elapsed_percent(window, now),
        reset_at: window.reset_at,
    }
}

pub(crate) fn reading_windows(reading: Option<&QuotaReading>, now: i64) -> Vec<WindowStatus> {
    reading
        .map(|r| {
            r.windows
                .iter()
                .filter(|w| window_counts(r, w, now))
                .map(|w| window_status(w, now))
                .collect()
        })
        .unwrap_or_default()
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub(crate) fn format_hhmm(unix_secs: i64) -> String {
    let secs = unix_secs.rem_euclid(86_400);
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    format!("{hours:02}:{mins:02}")
}

pub(crate) fn format_retry_time(until_secs: i64, now_secs: i64) -> String {
    let (Ok(until), Ok(now)) = (
        OffsetDateTime::from_unix_timestamp(until_secs),
        OffsetDateTime::from_unix_timestamp(now_secs),
    ) else {
        return format!("{} UTC", format_hhmm(until_secs));
    };
    let hhmm = format!("{:02}:{:02}", until.hour(), until.minute());
    if until.date() == now.date() {
        return format!("{hhmm} UTC");
    }
    let month = MONTHS[usize::from(u8::from(until.month()).saturating_sub(1))];
    if until.year() == now.year() {
        format!("{month} {}, {hhmm} UTC", until.day())
    } else {
        format!("{month} {}, {}, {hhmm} UTC", until.day(), until.year())
    }
}
