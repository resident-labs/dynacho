use std::cmp::Ordering;

use dyna_accounts_contracts::{BalanceState, QuotaReading, QuotaWindow};

use super::{
    LONG_FLOOR_PERCENT, LONG_RESERVE_PERCENT, LONG_WINDOW_SECONDS, MAX_READING_AGE_SECS,
    PACE_MINIMUM_SECS, REFRESH_INTERVAL_SECS, REFUSAL_WINDOW_SECS, RESERVE_HORIZON_SECS,
    SESSION_CEILING_PERCENT,
};

pub fn reading_is_current(reading: &QuotaReading, now_secs: i64) -> bool {
    reading.observed_at > 0
        && reading.observed_at <= now_secs
        && now_secs.saturating_sub(reading.observed_at) < MAX_READING_AGE_SECS
}

pub fn reading_is_fresh(reading: &QuotaReading, now_secs: i64) -> bool {
    reading.observed_at > 0
        && reading.observed_at <= now_secs
        && now_secs.saturating_sub(reading.observed_at) < REFRESH_INTERVAL_SECS
}

pub fn window_counts(reading: &QuotaReading, window: &QuotaWindow, now_secs: i64) -> bool {
    window.window_secs != REFUSAL_WINDOW_SECS || reading_is_fresh(reading, now_secs)
}

#[derive(Debug, Clone, Copy)]
pub struct RoutingPolicy {
    pub floor: f64,
    pub reserve: f64,
    pub reserve_horizon_secs: i64,
    pub session_ceiling: f64,
    pub pace: bool,
}

impl RoutingPolicy {
    pub fn gates() -> Self {
        Self {
            floor: LONG_FLOOR_PERCENT,
            reserve: LONG_RESERVE_PERCENT,
            reserve_horizon_secs: RESERVE_HORIZON_SECS,
            session_ceiling: SESSION_CEILING_PERCENT,
            pace: true,
        }
    }

    pub fn failover() -> Self {
        Self {
            floor: 0.0,
            reserve: 0.0,
            reserve_horizon_secs: 0,
            session_ceiling: 0.0,
            pace: false,
        }
    }

    fn gates_long(&self, window: &QuotaWindow, left: f64, now_secs: i64) -> bool {
        if left <= self.floor {
            return true;
        }
        let outside_horizon = match window.reset_at {
            None => true,
            Some(reset_at) => reset_at.saturating_sub(now_secs) > self.reserve_horizon_secs,
        };
        left <= self.reserve && outside_horizon
    }

    fn gates_short(&self, window: &QuotaWindow) -> bool {
        self.session_ceiling > 0.0 && window.used_percent >= self.session_ceiling
    }

    fn paced_short(&self, window: &QuotaWindow, now_secs: i64) -> bool {
        if !self.pace || window.window_secs <= 0 {
            return false;
        }
        let Some(reset_at) = window.reset_at else {
            return false;
        };
        let elapsed = window
            .window_secs
            .saturating_sub(reset_at.saturating_sub(now_secs));
        if elapsed < PACE_MINIMUM_SECS {
            return false;
        }
        let projected = window.used_percent * (window.window_secs as f64) / (elapsed as f64);
        projected >= self.session_ceiling
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RankClass {
    Running = 0,
    Unstarted = 1,
    Unknown = 2,
    Paid = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaHealth {
    Clear = 0,
    Gated = 1,
    Spent = 2,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountRank {
    pub class: RankClass,
    pub health: QuotaHealth,
    pub paced: bool,
    pub deadline: Option<i64>,
    pub left: f64,
    pub recovers_at: Option<i64>,
    pub(super) undated_spend: bool,
}

struct WindowScan<'a> {
    running: Option<&'a QuotaWindow>,
    short: Option<&'a QuotaWindow>,
    long_state: LongWindowState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LongWindowState {
    None,
    Unstarted,
    Started,
}

pub fn compute_rank(
    reading: Option<&QuotaReading>,
    model: &str,
    now_secs: i64,
    policy: RoutingPolicy,
) -> AccountRank {
    let mut rank = default_rank();
    let Some(reading) = reading.filter(|r| reading_is_current(r, now_secs)) else {
        return rank;
    };
    let Some(scan) = scan_windows(reading, model, now_secs, policy, &mut rank) else {
        return default_rank();
    };
    if reading.balance == BalanceState::Empty {
        rank.undated_spend = true;
        rank.health = QuotaHealth::Spent;
    }
    let unstarted_long = scan.long_state == LongWindowState::Unstarted;
    finalize_rank_class(
        &mut rank,
        reading.balance,
        scan.running,
        scan.short,
        unstarted_long,
    );
    rank
}

fn default_rank() -> AccountRank {
    AccountRank {
        class: RankClass::Unknown,
        health: QuotaHealth::Clear,
        paced: false,
        deadline: None,
        left: 0.0,
        recovers_at: None,
        undated_spend: false,
    }
}

fn scan_windows<'a>(
    reading: &'a QuotaReading,
    model: &str,
    now_secs: i64,
    policy: RoutingPolicy,
    rank: &mut AccountRank,
) -> Option<WindowScan<'a>> {
    let mut scan = WindowScan {
        running: None,
        short: None,
        long_state: LongWindowState::None,
    };
    for window in &reading.windows {
        if !quota_window_applies(window, model) || !window_counts(reading, window, now_secs) {
            continue;
        }
        let is_long = window.window_secs >= LONG_WINDOW_SECONDS;
        if window.reset_at.is_some_and(|r| r <= now_secs) {
            if is_long {
                return None;
            }
            continue;
        }
        apply_window_to_rank(window, is_long, now_secs, policy, rank);
        record_window_in_scan(&mut scan, window, is_long);
    }
    Some(scan)
}

fn record_window_in_scan<'a>(scan: &mut WindowScan<'a>, window: &'a QuotaWindow, is_long: bool) {
    if !is_long {
        if scan
            .short
            .is_none_or(|s| window.window_secs > s.window_secs)
        {
            scan.short = Some(window);
        }
        return;
    }
    if scan.long_state == LongWindowState::None {
        scan.long_state = LongWindowState::Unstarted;
    }
    if window.reset_at.is_some() {
        if should_replace_running(scan.running, window) {
            scan.running = Some(window);
        }
    } else if window.used_percent > 0.0 {
        scan.long_state = LongWindowState::Started;
    }
}

fn apply_window_to_rank(
    window: &QuotaWindow,
    is_long: bool,
    now_secs: i64,
    policy: RoutingPolicy,
    rank: &mut AccountRank,
) {
    let left = 100.0 - window.used_percent.round();
    if left <= 0.0 {
        rank.health = QuotaHealth::Spent;
        if let Some(reset_at) = window.reset_at {
            rank.recovers_at = Some(rank.recovers_at.map_or(reset_at, |r| r.max(reset_at)));
        } else {
            rank.undated_spend = true;
        }
    }
    if is_long {
        if policy.gates_long(window, left, now_secs) && rank.health == QuotaHealth::Clear {
            rank.health = QuotaHealth::Gated;
        }
    } else {
        if policy.gates_short(window) && rank.health == QuotaHealth::Clear {
            rank.health = QuotaHealth::Gated;
        }
        rank.paced = rank.paced || policy.paced_short(window, now_secs);
    }
}

fn should_replace_running(current: Option<&QuotaWindow>, next: &QuotaWindow) -> bool {
    let Some(curr) = current else {
        return true;
    };
    if next.used_percent > curr.used_percent {
        return true;
    }
    next.used_percent == curr.used_percent && next.reset_at < curr.reset_at
}

fn finalize_rank_class(
    rank: &mut AccountRank,
    balance: BalanceState,
    running: Option<&QuotaWindow>,
    short: Option<&QuotaWindow>,
    unstarted_long: bool,
) {
    if let Some(win) = running {
        rank.class = RankClass::Running;
        rank.deadline = win.reset_at;
        rank.left = 100.0 - win.used_percent;
    } else if unstarted_long {
        rank.class = RankClass::Unstarted;
        rank.left = 100.0;
    } else if let Some(win) = short.filter(|w| w.reset_at.is_some()) {
        rank.class = RankClass::Running;
        rank.deadline = win.reset_at;
        rank.left = 100.0 - win.used_percent;
    } else if balance == BalanceState::Prepaid {
        rank.class = RankClass::Paid;
    }
}

pub fn compare_ranks(a: &AccountRank, b: &AccountRank, a_id: &str, b_id: &str) -> Ordering {
    let a_spent = a.health == QuotaHealth::Spent;
    let b_spent = b.health == QuotaHealth::Spent;
    if a_spent != b_spent {
        return a_spent.cmp(&b_spent);
    }
    if a_spent {
        return compare_optional_asc(a.recovers_at, b.recovers_at).then_with(|| a_id.cmp(b_id));
    }
    a.health
        .cmp(&b.health)
        .then_with(|| a.class.cmp(&b.class))
        .then_with(|| {
            if a.class >= RankClass::Unknown {
                a_id.cmp(b_id)
            } else {
                a.paced
                    .cmp(&b.paced)
                    .then_with(|| compare_optional_asc(a.deadline, b.deadline))
                    .then_with(|| b.left.total_cmp(&a.left))
                    .then_with(|| a_id.cmp(b_id))
            }
        })
}

fn compare_optional_asc(a: Option<i64>, b: Option<i64>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

pub(crate) fn quota_window_applies(window: &QuotaWindow, model: &str) -> bool {
    let Some(scope_raw) = window.model.as_deref() else {
        return true;
    };
    let scope = canonical_model_key(scope_raw);
    !scope.is_empty() && canonical_model_key(model).contains(&scope)
}

pub fn canonical_model_key(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}
