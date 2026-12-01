const DAY_MS: i64 = 86_400_000;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub now_ms: i64,
    pub offset_minutes: i32,
}

impl Clock {
    fn local(self, at_ms: i64) -> i64 {
        at_ms + i64::from(self.offset_minutes) * 60_000
    }

    pub fn time(self, at_ms: i64) -> String {
        let minutes = self.local(at_ms).rem_euclid(DAY_MS) / 60_000;
        let (hour, minute) = (minutes / 60, minutes % 60);
        let half = if hour < 12 { "AM" } else { "PM" };
        format!("{}:{minute:02} {half}", (hour + 11) % 12 + 1)
    }

    pub fn day(self, at_ms: i64) -> i64 {
        self.local(at_ms).div_euclid(DAY_MS)
    }

    pub fn stamp(self, at_ms: i64) -> String {
        let day = self.day(at_ms);
        if day == self.day(self.now_ms) {
            return self.time(at_ms);
        }
        let (_, month, date) = civil_from_days(day);
        let name = MONTHS[(month - 1) as usize];
        format!("{name} {date}, {}", self.time(at_ms))
    }
}

pub fn utc_minute(at_ms: i64) -> String {
    let (_, month, date) = civil_from_days(at_ms.div_euclid(DAY_MS));
    let minutes = at_ms.rem_euclid(DAY_MS) / 60_000;
    let name = MONTHS[(month - 1) as usize];
    format!("{name} {date}, {:02}:{:02}", minutes / 60, minutes % 60)
}

pub fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month as u32, day as u32)
}
