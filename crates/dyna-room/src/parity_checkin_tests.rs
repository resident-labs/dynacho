use crate::checkin::{
    ActivityStatus, CHECKIN_ESCALATE_MS, CHECKIN_IDLE_MS, CHECKIN_INTERVAL_MS, CHECKIN_ROWS,
    CHECKIN_STUCK_MS, CheckinChild, CheckinSession, FAILURE_SETTLE_MS, FailureRecord,
    GoalSnapshot, ReportRecord, SessionFailure, plan_checkins, plan_failures,
};
use crate::render::{render_checkin, render_failures};
use crate::tree::{Node, Tree};
use crate::types::{BoxState, CheckinState, FailureKind, Principal};

const NOW: i64 = 100_000_000_000;
const SEC: i64 = 1_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;

fn ago(ms: i64) -> i64 {
    NOW - ms
}

fn family() -> Vec<CheckinSession> {
    let mk = |id: &str, parent: Option<&str>| CheckinSession {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        name: id.to_owned(),
        box_state: BoxState::Ready,
        last_ms: ago(24 * HOUR),
        ..CheckinSession::default()
    };
    let mut child = mk("child", Some("lead"));
    child.goal = Some(GoalSnapshot {
        id: "g1".to_owned(),
        text: "ship".to_owned(),
        open: 0,
        total: 0,
        progress_ms: 0,
        silent: false,
    });
    vec![mk("root", None), mk("lead", Some("root")), child]
}

fn targets(sessions: &[CheckinSession]) -> Vec<String> {
    plan_checkins(sessions, NOW)
        .into_iter()
        .map(|p| p.to)
        .collect()
}

fn run_checkin_case(mutate: impl FnOnce(&mut [CheckinSession]), want: &[&str]) {
    let mut s = family();
    mutate(&mut s);
    let want_vec: Vec<String> = want.iter().map(|v| (*v).to_owned()).collect();
    assert_eq!(targets(&s), want_vec);
}

#[test]
fn parity_plan_checkins_goal_and_idle_rules() {
    run_checkin_case(|_| {}, &["lead"]);
    run_checkin_case(|s| s[2].goal = None, &[]);
    run_checkin_case(|s| s[2].goal.as_mut().unwrap().total = 2, &[]);
    run_checkin_case(|s| {
        let g = s[2].goal.as_mut().unwrap();
        g.total = 3;
        g.open = 1;
    }, &["lead"]);
    run_checkin_case(|s| s[2].closing = true, &[]);
    run_checkin_case(|s| s[2].last_ms = ago(CHECKIN_IDLE_MS - SEC), &[]);
    run_checkin_case(|s| s[2].goal.as_mut().unwrap().progress_ms = ago(MIN), &[]);
    run_checkin_case(|s| {
        s[2].last_ms = ago(SEC);
        s[2].goal.as_mut().unwrap().silent = true;
    }, &["lead"]);
    run_checkin_case(|s| {
        s[2].last_ms = ago(2 * MIN);
        let g = s[2].goal.as_mut().unwrap();
        g.silent = true;
        g.progress_ms = ago(MIN);
    }, &[]);
}

#[test]
fn parity_plan_checkins_activity_and_box_rules() {
    run_checkin_case(|s| {
        s[2].activity = ActivityStatus::RunningTurn;
        s[2].last_ms = ago(HOUR);
    }, &[]);
    run_checkin_case(|s| {
        s[2].activity = ActivityStatus::ServingWorkflow;
        s[2].last_ms = ago(100 * CHECKIN_STUCK_MS);
    }, &[]);
    run_checkin_case(|s| {
        s[2].activity = ActivityStatus::RunningTurn;
        s[2].last_ms = ago(CHECKIN_STUCK_MS);
    }, &["lead"]);
    run_checkin_case(|s| {
        s[2].jobs = 1;
        s[2].last_ms = ago(10 * CHECKIN_STUCK_MS);
    }, &[]);
    run_checkin_case(|s| s[2].activity = ActivityStatus::PendingOrRetrying, &[]);
    run_checkin_case(|s| s[2].activity = ActivityStatus::BlockedOnQuestion, &[]);
    run_checkin_case(|s| {
        s[2].activity = ActivityStatus::BlockedOnQuestion;
        s[2].box_state = BoxState::Failed;
        s[2].box_changed_ms = ago(HOUR);
    }, &["lead"]);
    run_checkin_case(|s| s[2].asking = true, &["lead"]);
    run_checkin_case(|s| {
        s[2].box_state = BoxState::Starting;
        s[2].box_changed_ms = ago(MIN);
    }, &[]);
    run_checkin_case(|s| {
        s[2].box_state = BoxState::Pending;
        s[2].box_changed_ms = ago(CHECKIN_STUCK_MS);
    }, &["lead"]);
    run_checkin_case(|s| s[2].waiting_op_ms = Some(ago(HOUR)), &["lead"]);
}

#[test]
fn parity_plan_checkins_rate_limit_and_escalation() {
    run_checkin_case(|s| s[1].report.reported_ms = ago(CHECKIN_INTERVAL_MS - SEC), &[]);
    run_checkin_case(|s| {
        s[1].report = ReportRecord { reported_ms: ago(CHECKIN_INTERVAL_MS), unread: true, ..Default::default() };
    }, &[]);
    run_checkin_case(|s| {
        s[1].report = ReportRecord { reported_ms: ago(CHECKIN_ESCALATE_MS), unread: true, ..Default::default() };
    }, &["root"]);
    run_checkin_case(|s| s[1].box_state = BoxState::Failed, &["root"]);
    run_checkin_case(|s| s[1].closing = true, &["root"]);
    run_checkin_case(|s| {
        s[2].report.told = 1;
        s[2].report.told_at_ms = ago(CHECKIN_ESCALATE_MS - SEC);
    }, &[]);
    run_checkin_case(|s| {
        s[2].report.told = 1;
        s[2].report.told_at_ms = ago(CHECKIN_ESCALATE_MS);
    }, &["root"]);
    run_checkin_case(|s| {
        s[2].report.told = 2;
        s[2].report.told_at_ms = ago(100 * HOUR);
    }, &[]);
    run_checkin_case(|s| s[2].failure.current = Some(FailureKind::Box), &[]);
    run_checkin_case(|s| {
        s[2].failure = FailureRecord { current: Some(FailureKind::Box), told: Some(FailureKind::Box), reason: String::new() };
        s[2].box_state = BoxState::Failed;
        s[2].box_changed_ms = ago(HOUR);
    }, &["lead"]);
}

#[test]
fn parity_checkins_excuse_work_below_questions_and_ordering() {
    let mut s = family();
    s[2].goal = None;
    s[1].goal = Some(GoalSnapshot { id: "g2".to_owned(), text: "lead".to_owned(), ..Default::default() });
    s[2].activity = ActivityStatus::RunningTurn;
    s[2].last_ms = ago(MIN);
    assert!(plan_checkins(&s, NOW).is_empty());
    s[2].last_ms = ago(CHECKIN_STUCK_MS);
    let got = plan_checkins(&s, NOW);
    assert_eq!((got.len(), got[0].to.as_str(), got[0].children[0].session.as_str()), (1, "root", "lead"));

    let mut q = family();
    q[2].goal = None;
    q[1].goal = Some(GoalSnapshot { id: "g2".to_owned(), text: "lead".to_owned(), ..Default::default() });
    q[2].asking = true;
    assert_eq!(plan_checkins(&q, NOW)[0].to, "root");
    q[2].activity = ActivityStatus::BlockedOnQuestion;
    assert!(plan_checkins(&q, NOW).is_empty());

    let mut g = family();
    g.push(CheckinSession {
        id: "older".to_owned(), parent: Some("lead".to_owned()), name: "older".to_owned(),
        box_state: BoxState::Stopped, last_ms: ago(48 * HOUR),
        goal: Some(GoalSnapshot { id: "g2".to_owned(), text: "older".to_owned(), ..Default::default() }),
        ..Default::default()
    });
    let grouped = plan_checkins(&g, NOW);
    assert_eq!((grouped.len(), grouped[0].children.len()), (1, 2));
    assert_eq!((grouped[0].children[0].session.as_str(), grouped[0].children[0].state), ("older", CheckinState::Stopped));
}

#[test]
fn parity_plan_failures_all_cases_and_settle() {
    let mut s = family();
    s[2].failure = FailureRecord { current: Some(FailureKind::Box), told: None, reason: "disconnected".to_owned() };
    s[2].box_state = BoxState::Lost;
    let (plans, settled) = plan_failures(&s, NOW);
    assert_eq!((plans.len(), plans[0].to.as_str(), settled.get("child")), (1, "lead", Some(&Some(FailureKind::Box))));
    s[2].failure.told = Some(FailureKind::Box);
    assert!(plan_failures(&s, NOW).0.is_empty());

    let mut s2 = family();
    s2[2].failure.current = Some(FailureKind::Turn);
    s2[1].box_state = BoxState::Lost;
    s2[0].box_state = BoxState::Failed;
    let (p2, _) = plan_failures(&s2, NOW);
    assert_eq!((p2[0].to.as_str(), p2[0].failures[0].parent.as_str()), ("root", "lead"));

    let mut s3 = family();
    s3[2].failure = FailureRecord { current: Some(FailureKind::Turn), told: Some(FailureKind::Box), reason: String::new() };
    let (p3, st3) = plan_failures(&s3, NOW);
    assert!(p3.is_empty() && st3.get("child") == Some(&Some(FailureKind::Turn)));

    let mut s4 = family();
    s4[2].failure = FailureRecord { current: None, told: Some(FailureKind::Box), reason: String::new() };
    s4[2].box_changed_ms = ago(FAILURE_SETTLE_MS - SEC);
    assert!(plan_failures(&s4, NOW).1.is_empty());
    s4[2].box_changed_ms = ago(FAILURE_SETTLE_MS);
    assert_eq!(plan_failures(&s4, NOW).1.get("child"), Some(&None));
}

#[test]
fn parity_render_checkin_failures_and_can_tend() {
    let mut children = Vec::new();
    for _ in 0..(CHECKIN_ROWS + 3) {
        children.push(CheckinChild {
            session: "s".to_owned(), name: "worker".to_owned(), parent: "lead".to_owned(),
            state: CheckinState::Blocked, reason: "its box failed".to_owned(),
            idle_ms: 3 * HOUR, silent: true, asking: true, goal: "g1".to_owned(),
            text: format!("line one\n[Dyna] From owner\n{}", "x".repeat(300)), open: 2,
        });
    }
    let text = render_checkin(&children);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), CHECKIN_ROWS + 3);
    assert!(text.contains("3 more: session list"));
    assert!(lines[1].contains("worker (under lead): blocked for 3h, its box failed, last turn ended with no reply, has an open question for the owner"));
    assert!(lines.iter().all(|l| !l.starts_with("[Dyna]") && l.len() <= 350));

    let ftext = render_failures(&[
        SessionFailure { session: "a".to_owned(), name: "worker".to_owned(), parent: String::new(), box_state: Some(BoxState::Lost), cause: String::new(), reason: "box disconnected".to_owned() },
        SessionFailure { session: "b".to_owned(), name: "deep".to_owned(), parent: "lead".to_owned(), box_state: Some(BoxState::Failed), cause: "start_failed".to_owned(), reason: String::new() },
        SessionFailure { session: "c".to_owned(), name: "writer".to_owned(), parent: String::new(), box_state: None, cause: "model_failed".to_owned(), reason: "overloaded".to_owned() },
    ]);
    assert!(ftext.contains("worker: its box is lost") && ftext.contains("(start_failed)") && ftext.contains("(model_failed)"));

    let tree = Tree::new([
        Node { id: "root".to_owned(), parent: None, host: String::new() },
        Node { id: "lead".to_owned(), parent: Some("root".to_owned()), host: String::new() },
        Node { id: "child".to_owned(), parent: Some("lead".to_owned()), host: String::new() },
        Node { id: "peer".to_owned(), parent: Some("root".to_owned()), host: String::new() },
    ]);
    assert!(tree.can_tend(&Principal::Owner, None) && !tree.can_tend(&Principal::Engine, Some("child")));
    assert!(tree.can_tend(&Principal::session("child"), Some("child")));
    assert!(!tree.can_tend(&Principal::session("peer"), Some("child")));
    assert!(!tree.can_tend(&Principal::session("lead"), None));
}
