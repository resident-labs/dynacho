use std::collections::{BTreeMap, HashMap, HashSet};

use crate::models::{CheckinState, CheckinsConfig};

#[derive(Debug, Clone)]
pub(crate) struct SessionSnapshot {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub open: bool,
    pub busy: bool,
    pub holds_count: usize,
    pub latest_progress_ms: Option<i64>,
    pub state: CheckinState,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EscalationTarget {
    OwnerFeed,
    Parent(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckinNotice {
    pub session_id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EscalationNotice {
    pub target: EscalationTarget,
    pub sessions: Vec<String>,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RoomPlan {
    pub checkins: Vec<CheckinNotice>,
    pub escalations: Vec<EscalationNotice>,
    pub state_updates: BTreeMap<String, CheckinState>,
}

struct EscalatedChild {
    id: String,
    name: String,
    idle_ms: i64,
    holds_count: usize,
}

struct StallEval<'a> {
    now_ms: i64,
    cfg: &'a CheckinsConfig,
    plan: &'a mut RoomPlan,
    groups: &'a mut BTreeMap<EscalationTarget, Vec<EscalatedChild>>,
}

pub(crate) fn plan_room(
    sessions: &[SessionSnapshot],
    now_ms: i64,
    cfg: &CheckinsConfig,
) -> RoomPlan {
    let by_id: HashMap<&str, &SessionSnapshot> =
        sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    let excused = collect_excused_ancestors(sessions, &by_id, now_ms, cfg.stall_ms);
    let mut plan = RoomPlan::default();
    let mut groups: BTreeMap<EscalationTarget, Vec<EscalatedChild>> = BTreeMap::new();

    for s in sessions {
        if !s.open {
            continue;
        }
        if maybe_reset_recovered(s, &mut plan.state_updates) {
            continue;
        }
        if s.busy || s.holds_count == 0 || excused.contains(s.id.as_str()) {
            continue;
        }
        let Some(latest) = s.latest_progress_ms else {
            continue;
        };
        let idle_ms = now_ms.saturating_sub(latest);
        if idle_ms < cfg.stall_ms {
            continue;
        }
        let mut eval = StallEval {
            now_ms,
            cfg,
            plan: &mut plan,
            groups: &mut groups,
        };
        evaluate_stalled(s, latest, idle_ms, &mut eval);
    }

    build_escalation_notices(groups, &mut plan.escalations);
    plan
}

fn collect_excused_ancestors<'a>(
    sessions: &'a [SessionSnapshot],
    by_id: &HashMap<&'a str, &'a SessionSnapshot>,
    now_ms: i64,
    stall_ms: i64,
) -> HashSet<&'a str> {
    let mut excused = HashSet::new();
    for s in sessions {
        if !s.open {
            continue;
        }
        let fresh_progress = s.holds_count > 0
            && s.latest_progress_ms
                .is_some_and(|p| now_ms.saturating_sub(p) < stall_ms);
        if !s.busy && !fresh_progress {
            continue;
        }
        let mut cur = s.parent.as_deref();
        while let Some(pid) = cur {
            if !excused.insert(pid) {
                break;
            }
            cur = by_id.get(pid).and_then(|p| p.parent.as_deref());
        }
    }
    excused
}

fn maybe_reset_recovered(
    s: &SessionSnapshot,
    updates: &mut BTreeMap<String, CheckinState>,
) -> bool {
    let cleared = s.holds_count == 0;
    let advanced = s.state.told_count > 0
        && s.latest_progress_ms
            .is_some_and(|p| p > s.state.last_progress_seen_ms);
    if cleared || advanced {
        if s.state != CheckinState::default() {
            updates.insert(s.id.clone(), CheckinState::default());
        }
        return true;
    }
    false
}

fn evaluate_stalled(
    s: &SessionSnapshot,
    latest: i64,
    idle_ms: i64,
    eval: &mut StallEval<'_>,
) {
    let now_ms = eval.now_ms;
    let cfg = eval.cfg;
    if s.state.told_count == 0 {
        if s.state.last_checkin_ms > 0
            && now_ms.saturating_sub(s.state.last_checkin_ms) < cfg.checkin_interval_ms
        {
            return;
        }
        eval.plan.checkins.push(CheckinNotice {
            session_id: s.id.clone(),
            text: format_checkin_notice(s.holds_count, idle_ms),
        });
        eval.plan.state_updates.insert(
            s.id.clone(),
            CheckinState {
                told_count: 1,
                last_checkin_ms: now_ms,
                last_escalated_ms: s.state.last_escalated_ms,
                last_progress_seen_ms: latest,
            },
        );
        return;
    }
    if now_ms.saturating_sub(s.state.last_checkin_ms) < cfg.escalate_ms {
        return;
    }
    if s.state.last_escalated_ms > 0
        && now_ms.saturating_sub(s.state.last_escalated_ms) < cfg.escalate_ms
    {
        return;
    }
    let target = match &s.parent {
        Some(parent) => EscalationTarget::Parent(parent.clone()),
        None => EscalationTarget::OwnerFeed,
    };
    eval.groups.entry(target).or_default().push(EscalatedChild {
        id: s.id.clone(),
        name: s.name.clone(),
        idle_ms,
        holds_count: s.holds_count,
    });
    eval.plan.state_updates.insert(
        s.id.clone(),
        CheckinState {
            told_count: s.state.told_count.saturating_add(1),
            last_checkin_ms: s.state.last_checkin_ms,
            last_escalated_ms: now_ms,
            last_progress_seen_ms: latest,
        },
    );
}

fn build_escalation_notices(
    groups: BTreeMap<EscalationTarget, Vec<EscalatedChild>>,
    out: &mut Vec<EscalationNotice>,
) {
    for (target, mut children) in groups {
        children.sort_by(|a, b| b.idle_ms.cmp(&a.idle_ms).then_with(|| a.id.cmp(&b.id)));
        let sessions = children.iter().map(|c| c.id.clone()).collect();
        let text = format_escalation_notice(&children);
        out.push(EscalationNotice {
            target,
            sessions,
            text,
        });
    }
}

fn format_checkin_notice(holds_count: usize, idle_ms: i64) -> String {
    let noun = if holds_count == 1 { "hold" } else { "holds" };
    format!(
        "Check-in: {holds_count} open {noun} with no progress for {}. Continue work, report progress, or release finished holds.",
        round_duration(idle_ms)
    )
}

fn format_escalation_notice(children: &[EscalatedChild]) -> String {
    let mut lines = vec!["Stall escalation: open holds with no progress:".to_owned()];
    for child in children {
        let noun = if child.holds_count == 1 {
            "hold"
        } else {
            "holds"
        };
        lines.push(format!(
            "- {}: idle for {} ({} open {noun})",
            child.name,
            round_duration(child.idle_ms),
            child.holds_count
        ));
    }
    lines.join("\n")
}

fn round_duration(ms: i64) -> String {
    let minutes = ms / 60_000;
    if minutes < 1 {
        format!("{}s", (ms / 1_000).max(0))
    } else if minutes < 120 {
        format!("{minutes}m")
    } else {
        format!("{}h", minutes / 60)
    }
}
