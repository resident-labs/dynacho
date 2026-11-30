use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::types::{BoxState, CheckinState, FailureKind, GoalId, SessionId};

pub const CHECKIN_INTERVAL_MS: i64 = 30 * 60 * 1000;
pub const CHECKIN_IDLE_MS: i64 = 10 * 60 * 1000;
pub const CHECKIN_ESCALATE_MS: i64 = 60 * 60 * 1000;
pub const CHECKIN_STUCK_MS: i64 = 2 * 60 * 60 * 1000;
pub const CHECKIN_ROWS: usize = 12;
pub const FAILURE_SETTLE_MS: i64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    #[default]
    Idle,
    RunningTurn,
    ServingWorkflow,
    PendingOrRetrying,
    BlockedOnQuestion,
    LastTurnFailed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GoalSnapshot {
    pub id: GoalId,
    pub text: String,
    pub open: usize,
    pub total: usize,
    pub progress_ms: i64,
    pub silent: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReportRecord {
    pub told: usize,
    pub told_at_ms: i64,
    pub reported_ms: i64,
    pub unread: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FailureRecord {
    pub current: Option<FailureKind>,
    pub told: Option<FailureKind>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckinSession {
    pub id: SessionId,
    pub parent: Option<SessionId>,
    pub name: String,
    pub closing: bool,
    pub box_state: BoxState,
    pub box_changed_ms: i64,
    pub activity: ActivityStatus,
    pub last_ms: i64,
    pub jobs: usize,
    pub asking: bool,
    pub waiting_op_ms: Option<i64>,
    pub goal: Option<GoalSnapshot>,
    pub report: ReportRecord,
    pub failure: FailureRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckinChild {
    pub session: SessionId,
    pub name: String,
    pub parent: String,
    pub state: CheckinState,
    pub reason: String,
    pub idle_ms: i64,
    pub silent: bool,
    pub asking: bool,
    pub goal: GoalId,
    pub text: String,
    pub open: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckinPlan {
    pub to: SessionId,
    pub children: Vec<CheckinChild>,
    pub told: HashMap<SessionId, usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFailure {
    pub session: SessionId,
    pub name: String,
    pub parent: String,
    pub box_state: Option<BoxState>,
    pub cause: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailurePlan {
    pub to: SessionId,
    pub failures: Vec<SessionFailure>,
    pub told: HashMap<SessionId, usize>,
}

impl CheckinSession {
    fn recovering(&self, now_ms: i64) -> bool {
        self.failure.current != Some(FailureKind::Box)
            && self.failure.told == Some(FailureKind::Box)
            && now_ms.saturating_sub(self.box_changed_ms) < FAILURE_SETTLE_MS
    }

    fn can_read(&self, now_ms: i64) -> bool {
        let broken = matches!(self.box_state, BoxState::Failed | BoxState::Lost);
        !self.closing
            && !broken
            && (!self.report.unread
                || now_ms.saturating_sub(self.report.reported_ms) < CHECKIN_ESCALATE_MS)
    }

    fn stillness(&self, now_ms: i64) -> (Option<CheckinState>, &'static str, i64, bool) {
        let stuck = |from: i64| now_ms.saturating_sub(from) >= CHECKIN_STUCK_MS;
        match self.box_state {
            BoxState::Failed | BoxState::Lost => {
                return (
                    Some(CheckinState::Blocked),
                    "its box failed",
                    self.box_changed_ms,
                    false,
                );
            }
            BoxState::Pending | BoxState::Creating | BoxState::Starting => {
                return (
                    Some(CheckinState::Blocked),
                    "its box has not started",
                    self.box_changed_ms,
                    !stuck(self.box_changed_ms),
                );
            }
            _ => {}
        }
        match self.activity {
            ActivityStatus::ServingWorkflow => {
                return (Some(CheckinState::Idle), "", self.last_ms, false);
            }
            ActivityStatus::RunningTurn => {
                return (
                    Some(CheckinState::Blocked),
                    "its turn has run a long time",
                    self.last_ms,
                    !stuck(self.last_ms),
                );
            }
            ActivityStatus::PendingOrRetrying | ActivityStatus::BlockedOnQuestion => {
                return (None, "", 0, true);
            }
            ActivityStatus::Idle | ActivityStatus::LastTurnFailed => {}
        }
        if self.jobs > 0 {
            return (None, "", 0, true);
        }
        if let Some(waiting_ms) = self.waiting_op_ms {
            return (
                Some(CheckinState::Blocked),
                "it waits on an operation",
                waiting_ms,
                false,
            );
        }
        if self.activity == ActivityStatus::LastTurnFailed {
            return (
                Some(CheckinState::Blocked),
                "its last turn failed",
                self.last_ms,
                false,
            );
        }
        if self.box_state == BoxState::Stopped {
            (Some(CheckinState::Stopped), "", self.last_ms, false)
        } else {
            (Some(CheckinState::Idle), "", self.last_ms, false)
        }
    }
}

pub fn plan_checkins(sessions: &[CheckinSession], now_ms: i64) -> Vec<CheckinPlan> {
    let by_id: HashMap<&str, &CheckinSession> =
        sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let busy_below = collect_busy_below(sessions, &by_id, now_ms);
    let mut plans: HashMap<&str, CheckinPlan> = HashMap::new();

    for s in sessions {
        let Some(goal) = eligible_goal(s, &busy_below) else {
            continue;
        };
        let (Some(state), reason, mut since, false) = s.stillness(now_ms) else {
            continue;
        };
        if goal.progress_ms > since {
            since = goal.progress_ms;
        }
        let silent = goal.silent && goal.progress_ms <= s.last_ms;
        if !silent && now_ms.saturating_sub(since) < CHECKIN_IDLE_MS {
            continue;
        }
        if s.report.told > 0 && now_ms.saturating_sub(s.report.told_at_ms) < CHECKIN_ESCALATE_MS {
            continue;
        }
        let candidate = CheckinCandidate {
            session: s,
            goal,
            state,
            reason,
            since,
        };
        assign_checkin_plan(&mut plans, &candidate, &by_id, now_ms);
    }

    let mut result: Vec<CheckinPlan> = plans.into_values().collect();
    for plan in &mut result {
        plan.children.sort_by(|a, b| {
            b.idle_ms
                .cmp(&a.idle_ms)
                .then_with(|| a.session.cmp(&b.session))
        });
    }
    result.sort_by(|a, b| a.to.cmp(&b.to));
    result
}

fn collect_busy_below<'a>(
    sessions: &'a [CheckinSession],
    by_id: &HashMap<&'a str, &'a CheckinSession>,
    now_ms: i64,
) -> HashSet<&'a str> {
    let mut busy = HashSet::new();
    for s in sessions {
        if !s.stillness(now_ms).3 {
            continue;
        }
        let mut cur = s.parent.as_deref();
        while let Some(pid) = cur {
            if !busy.insert(pid) {
                break;
            }
            cur = by_id.get(pid).and_then(|p| p.parent.as_deref());
        }
    }
    busy
}

fn eligible_goal<'a>(s: &'a CheckinSession, busy: &HashSet<&str>) -> Option<&'a GoalSnapshot> {
    let goal = s.goal.as_ref()?;
    if goal.id.is_empty()
        || s.activity == ActivityStatus::ServingWorkflow
        || s.closing
        || busy.contains(s.id.as_str())
        || (s.failure.current.is_some() && s.failure.current != s.failure.told)
        || (goal.total > 0 && goal.open == 0)
    {
        return None;
    }
    Some(goal)
}

struct CheckinCandidate<'a> {
    session: &'a CheckinSession,
    goal: &'a GoalSnapshot,
    state: CheckinState,
    reason: &'static str,
    since: i64,
}

fn assign_checkin_plan<'a>(
    plans: &mut HashMap<&'a str, CheckinPlan>,
    candidate: &CheckinCandidate<'a>,
    by_id: &HashMap<&'a str, &'a CheckinSession>,
    now_ms: i64,
) {
    let s = candidate.session;
    let goal = candidate.goal;
    let state = candidate.state;
    let reason = candidate.reason;
    let since = candidate.since;
    let above = ancestors(s, by_id);
    for (idx, to) in above.iter().enumerate().skip(s.report.told) {
        if !to.can_read(now_ms) {
            continue;
        }
        if !plans.contains_key(to.id.as_str()) {
            if to.report.unread
                || now_ms.saturating_sub(to.report.reported_ms) < CHECKIN_INTERVAL_MS
            {
                break;
            }
            plans.insert(
                to.id.as_str(),
                CheckinPlan {
                    to: to.id.clone(),
                    children: Vec::new(),
                    told: HashMap::new(),
                },
            );
        }
        if let Some(plan) = plans.get_mut(to.id.as_str()) {
            let parent = if idx > 0 {
                s.parent
                    .as_deref()
                    .and_then(|pid| by_id.get(pid))
                    .map(|p| p.name.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            plan.children.push(CheckinChild {
                session: s.id.clone(),
                name: s.name.clone(),
                parent,
                state,
                reason: reason.to_owned(),
                idle_ms: now_ms.saturating_sub(since),
                silent: goal.silent,
                asking: s.asking,
                goal: goal.id.clone(),
                text: goal.text.clone(),
                open: goal.open,
            });
            plan.told.insert(s.id.clone(), idx + 1);
        }
        break;
    }
}

pub fn plan_failures(
    sessions: &[CheckinSession],
    now_ms: i64,
) -> (Vec<FailurePlan>, HashMap<SessionId, Option<FailureKind>>) {
    let by_id: HashMap<&str, &CheckinSession> =
        sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut settled = HashMap::new();
    let mut plans: Vec<FailurePlan> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();

    for s in sessions {
        if s.closing || s.failure.current == s.failure.told || s.recovering(now_ms) {
            continue;
        }
        settled.insert(s.id.clone(), s.failure.current);
        if s.failure.current.is_none()
            || (s.failure.current == Some(FailureKind::Turn)
                && s.failure.told == Some(FailureKind::Box))
        {
            continue;
        }
        record_failure_plan(s, &by_id, now_ms, &mut plans, &mut index);
    }
    (plans, settled)
}

fn record_failure_plan<'a>(
    s: &'a CheckinSession,
    by_id: &HashMap<&'a str, &'a CheckinSession>,
    now_ms: i64,
    plans: &mut Vec<FailurePlan>,
    index: &mut HashMap<&'a str, usize>,
) {
    let above = ancestors(s, by_id);
    if above.is_empty() {
        return;
    }
    let at = above
        .iter()
        .position(|p| p.can_read(now_ms))
        .unwrap_or(above.len() - 1);
    let to = above[at];
    let plan_idx = *index.entry(to.id.as_str()).or_insert_with(|| {
        let i = plans.len();
        plans.push(FailurePlan {
            to: to.id.clone(),
            failures: Vec::new(),
            told: HashMap::new(),
        });
        i
    });
    let parent = if at > 0 {
        s.parent
            .as_deref()
            .and_then(|pid| by_id.get(pid))
            .map(|p| p.name.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    plans[plan_idx].failures.push(SessionFailure {
        session: s.id.clone(),
        name: s.name.clone(),
        parent,
        box_state: (s.failure.current == Some(FailureKind::Box)).then_some(s.box_state),
        cause: String::new(),
        reason: s.failure.reason.clone(),
    });
    plans[plan_idx]
        .told
        .insert(s.id.clone(), s.report.told.max(at + 1));
}

fn ancestors<'a>(
    s: &CheckinSession,
    by_id: &HashMap<&'a str, &'a CheckinSession>,
) -> Vec<&'a CheckinSession> {
    let mut above = Vec::new();
    let mut cur = s.parent.as_deref();
    while let Some(pid) = cur {
        let Some(&parent) = by_id.get(pid) else {
            break;
        };
        above.push(parent);
        cur = parent.parent.as_deref();
    }
    above
}
