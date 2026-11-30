use std::collections::BTreeMap;

use dyna_room::tree::{Node, Tree};
use dyna_room::types::Principal;
use serde_json::json;

use crate::models::{
    LEASE_MS, Lease, MAX_WORKFLOW_COUNT, MAX_WORKFLOW_TIMEOUT_SECS, STEP_BRANCH_RETENTION_MS,
    ServiceEventRow, StepKind, StepState, StepUsage, WORKER_MEMORY_BYTES, WorkflowEffective,
    WorkflowFeature, WorkflowRunRecord, WorkflowSetting, WorkflowSettings, WorkflowStarters,
    WorkflowState, WorkflowStepRecord,
};
use crate::rules::{
    ClaimOutcome, ClaimRequest, EnqueueOutcome, PauseState, RuleError, StartContext,
    StepBranchCandidate, StepBranchExpiryInput, ack_service_event, apply_pause_transition,
    can_manage_workflow, check_can_manage_workflow, check_can_start, check_feature_allowed,
    check_profiles_allowed, claim_service_events, effective_timeout_secs, effective_worker_limit,
    enqueue_service_event, filter_deletable_remote_branches, is_step_branch_name, is_step_paused,
    render_workflow_context_section, renew_service_lease, resolve_running_worker,
    select_expired_step_branches, service_key_counts, service_restart_backoff_secs,
    settings_changed, settings_over, validate_settings_change,
};

fn sample_tree() -> Tree {
    Tree::new([
        Node {
            id: "root".to_owned(),
            parent: None,
            host: String::new(),
        },
        Node {
            id: "lead".to_owned(),
            parent: Some("root".to_owned()),
            host: String::new(),
        },
        Node {
            id: "sub".to_owned(),
            parent: Some("lead".to_owned()),
            host: String::new(),
        },
        Node {
            id: "plain".to_owned(),
            parent: Some("root".to_owned()),
            host: String::new(),
        },
        Node {
            id: "wf_sess".to_owned(),
            parent: Some("lead".to_owned()),
            host: String::new(),
        },
    ])
}

fn step_row(key: &str, name: &str, kind: StepKind, state: StepState) -> WorkflowStepRecord {
    WorkflowStepRecord {
        key: key.to_owned(),
        parent: String::new(),
        kind,
        name: name.to_owned(),
        phase: String::new(),
        lane: String::new(),
        profile: String::new(),
        detail: String::new(),
        version: 1,
        state,
        worker_session_id: String::new(),
        result: String::new(),
        reason: String::new(),
        raw_text: String::new(),
        tool_calls: 0,
        usage: StepUsage::default(),
        started_at_ms: 0,
        ended_at_ms: None,
        last_activity_ms: None,
    }
}

#[test]
fn authority_checks_match_tree_and_ended_precedence() {
    let tree = sample_tree();
    assert!(can_manage_workflow(&tree, &Principal::Owner, "wf_sess"));
    assert!(can_manage_workflow(&tree, &Principal::session("lead"), "wf_sess"));
    assert!(can_manage_workflow(&tree, &Principal::session("root"), "wf_sess"));
    assert!(!can_manage_workflow(&tree, &Principal::session("sub"), "wf_sess"));
    assert!(!can_manage_workflow(&tree, &Principal::session("plain"), "wf_sess"));
    assert!(!can_manage_workflow(&tree, &Principal::session("wf_sess"), "wf_sess"));

    let ended_run = WorkflowRunRecord {
        id: "wf_1".to_owned(),
        room_id: "r1".to_owned(),
        session_id: "wf_sess".to_owned(),
        name: "sweep".to_owned(),
        state: WorkflowState::Done,
        ..WorkflowRunRecord::default()
    };
    assert!(matches!(
        check_can_manage_workflow(&tree, &Principal::session("plain"), &ended_run),
        Err(RuleError::RunEnded { .. })
    ));
}

#[test]
fn resolves_running_worker_by_label_or_unique_prefix() {
    let steps = vec![
        step_row("abcdef111111", "review-1", StepKind::Agent, StepState::Running),
        step_row("abc999222222", "review-2", StepKind::Agent, StepState::Running),
        step_row("abcdef999999", "done-1", StepKind::Agent, StepState::Done),
        step_row("abcdef888888", "cmd-1", StepKind::Command, StepState::Running),
    ];
    assert_eq!(
        resolve_running_worker(&steps, "review-1").expect("by label"),
        "abcdef111111"
    );
    assert_eq!(
        resolve_running_worker(&steps, "abcd").expect("by unique prefix"),
        "abcdef111111"
    );
    assert!(matches!(
        resolve_running_worker(&steps, "abc"),
        Err(RuleError::AmbiguousOrUnknownWorker { running }) if running.len() == 2
    ));
    assert!(matches!(
        resolve_running_worker(&steps, "missing"),
        Err(RuleError::AmbiguousOrUnknownWorker { .. })
    ));
    assert_eq!(
        resolve_running_worker(&steps[2..], "done-1"),
        Err(RuleError::NoRunningWorker)
    );
}

#[test]
fn switch_settings_match_features_and_override_chain_works() {
    let tail = &WorkflowSetting::ALL[WorkflowSetting::ALL.len() - WorkflowFeature::ALL.len()..];
    for (setting, feature) in tail.iter().zip(WorkflowFeature::ALL.iter()) {
        assert_eq!(setting.as_str(), feature.as_str());
        assert_eq!(feature.as_setting(), *setting);
    }

    let global = WorkflowSettings {
        start: Some(WorkflowStarters::Leads),
        max_runs: Some(9),
        run: Some(false),
        ..WorkflowSettings::default()
    };
    let inherited = settings_over(&global, &WorkflowEffective::default());
    assert_eq!(inherited.start, WorkflowStarters::Leads);
    assert_eq!(inherited.max_runs, 9);
    assert!(!inherited.allows(WorkflowFeature::Run));

    let room = WorkflowSettings {
        max_runs: Some(0),
        run: Some(true),
        ..WorkflowSettings::default()
    };
    let effective = settings_over(&room, &inherited);
    assert_eq!(effective.max_runs, 0);
    assert!(effective.allows(WorkflowFeature::Run));

    let cleared = settings_changed(&room, &WorkflowSettings::default(), &[WorkflowSetting::Run]);
    let after_clear = settings_over(&cleared, &inherited);
    assert!(!after_clear.allows(WorkflowFeature::Run));
}

#[test]
fn validates_settings_change_bounds_and_conflicts() {
    assert!(validate_settings_change(&WorkflowSettings::default(), &[], &[], &[]).is_err());
    let conflict = WorkflowSettings {
        start: Some(WorkflowStarters::Root),
        ..WorkflowSettings::default()
    };
    assert!(validate_settings_change(&conflict, &[WorkflowSetting::Start], &[], &[]).is_err());
    let over_count = WorkflowSettings {
        max_runs: Some(MAX_WORKFLOW_COUNT + 1),
        ..WorkflowSettings::default()
    };
    assert!(validate_settings_change(&over_count, &[], &[], &[]).is_err());
    let over_timeout = WorkflowSettings {
        timeout: Some(MAX_WORKFLOW_TIMEOUT_SECS + 1),
        ..WorkflowSettings::default()
    };
    assert!(validate_settings_change(&over_timeout, &[], &[], &[]).is_err());
}

#[test]
fn enforces_start_profiles_features_and_context_section() {
    let tree = sample_tree();
    let leads_eff = settings_over(
        &WorkflowSettings {
            start: Some(WorkflowStarters::Leads),
            profiles: vec!["fast".to_owned()],
            merge: Some(false),
            post: Some(false),
            ..WorkflowSettings::default()
        },
        &WorkflowEffective::default(),
    );
    let plain_ctx = StartContext::default();
    let lead_ctx = StartContext { is_workflow_session: false, has_children: true };
    let wf_ctx = StartContext { is_workflow_session: true, has_children: false };
    assert!(check_can_start(&Principal::Owner, &tree, plain_ctx, &leads_eff).is_ok());
    assert!(check_can_start(&Principal::session("root"), &tree, plain_ctx, &leads_eff).is_ok());
    assert!(check_can_start(&Principal::session("lead"), &tree, lead_ctx, &leads_eff).is_ok());
    assert!(matches!(
        check_can_start(&Principal::session("plain"), &tree, plain_ctx, &leads_eff),
        Err(RuleError::RefusedBySetting { setting: WorkflowSetting::Start, .. })
    ));
    assert!(matches!(
        check_can_start(&Principal::session("wf_sess"), &tree, wf_ctx, &WorkflowEffective::default()),
        Err(RuleError::Forbidden(_))
    ));
    assert!(check_profiles_allowed(&leads_eff, &["fast".to_owned()]).is_ok());
    assert!(check_profiles_allowed(&leads_eff, &["deep".to_owned()]).is_err());
    assert!(check_feature_allowed(&leads_eff, WorkflowFeature::Merge).is_err());
    assert!(check_feature_allowed(&leads_eff, WorkflowFeature::Run).is_ok());
    assert_eq!(
        render_workflow_context_section(&leads_eff).as_deref(),
        Some("Workflows: started by leads (root and sessions that have started a child)\nOff: merge(), post()")
    );
    assert_eq!(render_workflow_context_section(&WorkflowEffective::default()), None);
}

#[test]
fn worker_limit_timeout_and_pause_transitions() {
    let eff = settings_over(
        &WorkflowSettings {
            max_workers: Some(3),
            timeout: Some(90),
            ..WorkflowSettings::default()
        },
        &WorkflowEffective::default(),
    );
    assert_eq!(effective_worker_limit(16 * WORKER_MEMORY_BYTES, &eff), 3);
    assert_eq!(effective_worker_limit(2 * WORKER_MEMORY_BYTES, &eff), 2);
    assert_eq!(effective_timeout_secs(None, &eff), 90);
    assert_eq!(effective_timeout_secs(Some(15), &eff), 15);

    let mut pause = PauseState::default();
    apply_pause_transition(&mut pause, None, true);
    assert!(is_step_paused(&pause, "a"));
    assert!(is_step_paused(&pause, "b"));
    apply_pause_transition(&mut pause, Some("a"), false);
    assert!(!is_step_paused(&pause, "a"));
    assert!(is_step_paused(&pause, "b"));
    apply_pause_transition(&mut pause, Some("a"), true);
    assert!(is_step_paused(&pause, "a"));
    apply_pause_transition(&mut pause, None, false);
    assert!(!is_step_paused(&pause, "a"));
    apply_pause_transition(&mut pause, Some("a"), true);
    assert!(is_step_paused(&pause, "a"));
    assert!(!is_step_paused(&pause, "b"));
}

fn service_row(id: i64, key: &str) -> ServiceEventRow {
    ServiceEventRow {
        row_id: id,
        key: key.to_owned(),
        event: json!({"id": id}),
        attempts: 0,
        lease: Lease::default(),
        created_at_ms: id,
    }
}

fn claim(queue: &mut Vec<ServiceEventRow>, owner: &str, now_ms: i64) -> ClaimOutcome {
    claim_service_events(
        queue,
        &ClaimRequest {
            owner,
            now_ms,
            limit: 10,
        },
    )
}

#[test]
fn service_queue_latest_and_key_counts() {
    let mut queue = Vec::new();
    assert_eq!(
        enqueue_service_event(&mut queue, service_row(1, "pr-1"), true),
        EnqueueOutcome::Appended
    );
    assert_eq!(
        enqueue_service_event(&mut queue, service_row(2, "pr-1"), true),
        EnqueueOutcome::Replaced { previous_row_id: 1 }
    );
    enqueue_service_event(&mut queue, service_row(3, "pr-2"), false);

    let first = claim(&mut queue, "host-1", 0);
    assert_eq!(first.claimed.len(), 2);
    assert_eq!(
        enqueue_service_event(&mut queue, service_row(4, "pr-1"), true),
        EnqueueOutcome::Appended
    );
    let counts = service_key_counts(&queue);
    assert_eq!(counts[0].waiting, 1);
    assert_eq!(counts[0].in_flight, 1);
}

#[test]
fn live_lease_is_never_redelivered_and_serializes_the_key() {
    let mut queue = vec![service_row(1, "pr-1"), service_row(2, "pr-1")];
    let first = claim(&mut queue, "host-1", 0);
    assert_eq!(first.claimed.len(), 1);
    let second = claim(&mut queue, "host-2", LEASE_MS - 1);
    assert!(second.claimed.is_empty());
    assert_eq!(second.retry_at_ms, Some(LEASE_MS));
    let own = claim(&mut queue, "host-1", LEASE_MS - 1);
    assert!(own.claimed.is_empty());
    assert_eq!(own.retry_at_ms, None);
}

#[test]
fn expired_lease_is_reclaimed_and_renewal_keeps_it() {
    let mut queue = vec![service_row(1, "pr-1")];
    claim(&mut queue, "host-1", 0);
    assert!(renew_service_lease(&mut queue, 1, "host-1", LEASE_MS - 1));
    assert!(!renew_service_lease(&mut queue, 1, "host-2", LEASE_MS - 1));
    assert!(claim(&mut queue, "host-2", LEASE_MS + 5).claimed.is_empty());
    let taken = claim(&mut queue, "host-2", 2 * LEASE_MS);
    assert_eq!(taken.claimed.len(), 1);
    assert_eq!(taken.claimed[0].attempts, 2);
    assert_eq!(queue[0].lease.claimed_by, "host-2");
    assert!(!renew_service_lease(&mut queue, 1, "host-1", 2 * LEASE_MS));
}

#[test]
fn service_queue_redelivery_poison_cap_and_backoff() {
    let mut queue = vec![service_row(2, "pr-1"), service_row(3, "pr-2")];
    let _ = claim(&mut queue, "host-1", 0);
    enqueue_service_event(&mut queue, service_row(4, "pr-1"), true);

    let redeliv1 = claim(&mut queue, "host-2", LEASE_MS);
    assert_eq!(redeliv1.claimed.len(), 2);
    assert_eq!(redeliv1.claimed[0].attempts, 2);
    let redeliv2 = claim(&mut queue, "host-3", 2 * LEASE_MS);
    assert_eq!(redeliv2.claimed[0].attempts, 3);
    let poisoned = claim(&mut queue, "host-4", 3 * LEASE_MS);
    assert_eq!(poisoned.poisoned.len(), 2);
    assert_eq!(poisoned.claimed.len(), 1);
    assert_eq!(poisoned.claimed[0].row_id, 4);

    assert!(ack_service_event(&mut queue, 4, "host-4").is_some());
    assert!(queue.is_empty());
}

#[test]
fn service_queue_ack_requires_the_claiming_owner() {
    let mut queue = vec![service_row(2, "pr-1")];
    let _ = claim(&mut queue, "host-1", 0);
    assert!(ack_service_event(&mut queue, 2, "host-3").is_none());
    assert_eq!(queue.len(), 1);
    assert!(ack_service_event(&mut queue, 2, "host-1").is_some());
    assert!(queue.is_empty());
}

#[test]
fn service_restart_backoff_grows_and_caps() {
    assert_eq!(service_restart_backoff_secs(0), 0);
    assert_eq!(service_restart_backoff_secs(1), 60);
    assert_eq!(service_restart_backoff_secs(2), 300);
    assert_eq!(service_restart_backoff_secs(3), 1800);
    assert_eq!(service_restart_backoff_secs(9), 1800);
}

fn branch_candidate(key: &str, branch: &str, commit: &str, ended: i64) -> StepBranchCandidate {
    StepBranchCandidate {
        room_id: "room".to_owned(),
        repo: "owner/repo".to_owned(),
        branch: branch.to_owned(),
        commit: commit.to_owned(),
        run_state: WorkflowState::Done,
        run_ended_at_ms: Some(ended),
        step_key: key.to_owned(),
        step_kind: StepKind::Agent,
        session_branch: "work".to_owned(),
        unpublished: false,
    }
}

#[test]
fn selects_and_filters_expired_step_branches_with_14_day_retention() {
    let oid = "0123456789abcdef0123456789abcdef01234567";
    let moved_oid = "ffffffffffffffffffffffffffffffffffffffff";
    assert!(is_step_branch_name("work", "0123456789ab", "work-0123456789ab"));
    assert!(!is_step_branch_name("work", "0123456789ab", "work-run"));
    let end = 100_000i64;
    let at_cutoff = end + STEP_BRANCH_RETENTION_MS;
    let candidates = vec![
        branch_candidate("0123456789ab", "work-0123456789ab", oid, end),
        branch_candidate("1123456789ab", "work-1123456789ab", oid, end),
        branch_candidate("2123456789ab", "work-2123456789ab", oid, end),
    ];
    let enabled = vec![("room".to_owned(), "owner/repo".to_owned())];
    let sessions = vec![("owner/repo".to_owned(), "work-2123456789ab".to_owned())];
    let before = select_expired_step_branches(&StepBranchExpiryInput {
        candidates: &candidates,
        session_branches: &sessions,
        open_pr_heads: &[],
        expiry_enabled_repos: &enabled,
        now_ms: at_cutoff - 1,
    });
    assert!(before.is_empty());

    let expired = select_expired_step_branches(&StepBranchExpiryInput {
        candidates: &candidates,
        session_branches: &sessions,
        open_pr_heads: &[],
        expiry_enabled_repos: &enabled,
        now_ms: at_cutoff,
    });
    assert_eq!(expired.len(), 2);

    let mut tips = BTreeMap::new();
    tips.insert("refs/heads/work-0123456789ab".to_owned(), oid.to_owned());
    tips.insert("refs/heads/work-1123456789ab".to_owned(), moved_oid.to_owned());
    let mut pr_refs = BTreeMap::new();
    pr_refs.insert("refs/heads/work-0123456789ab".to_owned(), false);
    pr_refs.insert("refs/heads/work-1123456789ab".to_owned(), false);
    let deletable = filter_deletable_remote_branches(&expired, &tips, &pr_refs);
    assert_eq!(deletable.len(), 1);
    assert_eq!(deletable[0].branch, "work-0123456789ab");
}

#[test]
fn resumed_child_pins_and_extends_parent_step_branch_retention() {
    let oid = "0123456789abcdef0123456789abcdef01234567";
    let parent_end = 100_000i64;
    let first_cutoff = parent_end + STEP_BRANCH_RETENTION_MS;
    let parent = branch_candidate("0123456789ab", "work-0123456789ab", oid, parent_end);
    let mut running_child = parent.clone();
    running_child.session_branch = "child".to_owned();
    running_child.run_state = WorkflowState::Running;
    running_child.run_ended_at_ms = None;
    let enabled = vec![("room".to_owned(), "owner/repo".to_owned())];

    let while_running = select_expired_step_branches(&StepBranchExpiryInput {
        candidates: &[parent.clone(), running_child.clone()],
        session_branches: &[],
        open_pr_heads: &[],
        expiry_enabled_repos: &enabled,
        now_ms: first_cutoff + STEP_BRANCH_RETENTION_MS,
    });
    assert!(while_running.is_empty());

    let mut ended_child = running_child;
    ended_child.run_state = WorkflowState::Done;
    ended_child.run_ended_at_ms = Some(first_cutoff);
    let second_cutoff = first_cutoff + STEP_BRANCH_RETENTION_MS;

    let before_second = select_expired_step_branches(&StepBranchExpiryInput {
        candidates: &[parent.clone(), ended_child.clone()],
        session_branches: &[],
        open_pr_heads: &[],
        expiry_enabled_repos: &enabled,
        now_ms: second_cutoff - 1,
    });
    assert!(before_second.is_empty());

    let at_second = select_expired_step_branches(&StepBranchExpiryInput {
        candidates: &[parent, ended_child],
        session_branches: &[],
        open_pr_heads: &[],
        expiry_enabled_repos: &enabled,
        now_ms: second_cutoff,
    });
    assert_eq!(at_second.len(), 1);
    assert_eq!(at_second[0].branch, "work-0123456789ab");
}

#[test]
fn lease_flattens_into_records_and_defaults_when_absent() {
    let mut run = WorkflowRunRecord::default();
    run.lease.take("host-1", 5);
    let text = serde_json::to_string(&run).expect("serialize");
    assert!(text.contains("\"claimed_by\":\"host-1\""));
    let back: WorkflowRunRecord = serde_json::from_str(&text).expect("parse");
    assert_eq!(back.lease, run.lease);
    let bare: ServiceEventRow =
        serde_json::from_value(json!({"row_id": 1, "key": "k", "event": null})).expect("parse");
    assert!(!bare.lease.is_claimed());
    assert!(!bare.lease.is_live(0));
}
