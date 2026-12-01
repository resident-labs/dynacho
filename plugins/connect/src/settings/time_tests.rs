use super::time::{ago, left};

const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;

#[test]
fn spans_read_in_the_largest_whole_unit() {
    assert_eq!(ago(1_000, 990), "just now");
    assert_eq!(ago(10_000, 10_000 - 61), "1 minute ago");
    assert_eq!(ago(10 * DAY, 10 * DAY - 3 * HOUR - 5), "3 hours ago");
    assert_eq!(left(0, 2 * DAY + HOUR), "2 days");
    assert_eq!(left(100, 50), "1 minute");
}
