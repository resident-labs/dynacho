use std::sync::Arc;

use crate::poller::Poller;
use crate::tests::fake_github::{FakeCheck, FakeGitHub, FakePull};
use crate::tests::memory_store::MemoryPollStore;
use crate::types::{PrCI, PrChangeKind, PrState, PrSummary, TrackedPr};

struct PrRig {
    store: MemoryPollStore,
    github: Arc<FakeGitHub>,
    poller: Poller<MemoryPollStore, Arc<FakeGitHub>>,
}

impl PrRig {
    fn new() -> Self {
        let store = MemoryPollStore::new();
        let github = FakeGitHub::new();
        let poller = Poller::new(store.clone(), github.client());
        Self {
            store,
            github,
            poller,
        }
    }

    fn open(&self, mut pull: FakePull) {
        let repo = pull.repo.clone();
        let number = pull.number;
        if pull.head.is_empty() {
            pull.head = "head1".to_string();
        }
        let head = pull.head.clone();
        self.github.add(pull);
        self.store.track_pr(TrackedPr {
            pr: PrSummary {
                repo: repo.clone(),
                number,
                url: format!("https://github.com/{repo}/pull/{number}"),
                title: format!("PR {number}"),
                author: "owner-account".to_string(),
                state: PrState::Open,
                head,
                ci: PrCI::Unread,
                ..PrSummary::default()
            },
            session_id: "child".to_string(),
            head_repo: repo,
            ..TrackedPr::default()
        });
    }

    async fn pass(&self) {
        self.poller.pass().await.unwrap();
    }

    fn set_checks(&self, rollup: &str, checks: Vec<FakeCheck>) {
        self.github.edit("owner/repo", 1, |p| {
            p.rollup = rollup.to_string();
            p.checks = Some(checks);
            p.failed_checks.clear();
        });
    }

    fn ci_wakes(&self, kind: PrChangeKind) -> usize {
        self.store
            .tracked_wakes()
            .iter()
            .flat_map(|w| w.changes.iter())
            .filter(|c| c.kinds.contains(&kind))
            .count()
    }

    fn stored_ci(&self) -> PrCI {
        self.store.get_pr("owner/repo", 1).unwrap().pr.ci
    }
}

fn check(name: &str, status: &str, conclusion: &str) -> FakeCheck {
    FakeCheck {
        name: name.to_string(),
        status: status.to_string(),
        conclusion: conclusion.to_string(),
        ..FakeCheck::default()
    }
}

#[tokio::test]
async fn test_pr_ci_waits_for_every_context_and_reports_cancellation() {
    let r = PrRig::new();
    r.open(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        rollup: "FAILURE".to_string(),
        checks: Some(vec![
            check("verify", "", ""),
            check("build linux", "QUEUED", ""),
            check("build macos-x64", "", "CANCELLED"),
            check("lint", "", "SUCCESS"),
        ]),
        ..FakePull::default()
    });
    for _ in 0..3 {
        r.pass().await;
    }
    assert!(r.store.ci_finished_events().is_empty());
    assert_eq!(r.ci_wakes(PrChangeKind::CiFailed), 0);
    assert_eq!(r.stored_ci(), PrCI::Pending);
    r.set_checks(
        "FAILURE",
        vec![
            check("verify", "", "SUCCESS"),
            check("build linux", "", "SUCCESS"),
            check("build macos-x64", "", "CANCELLED"),
            check("lint", "", "NEUTRAL"),
        ],
    );
    r.pass().await;
    r.pass().await;
    let finished = r.store.ci_finished_events();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].result, PrCI::Cancelled);
    assert_eq!(r.stored_ci(), PrCI::Cancelled);
    assert_eq!(r.ci_wakes(PrChangeKind::CiCancelled), 1);
    assert_eq!(r.ci_wakes(PrChangeKind::CiFailed), 0);
    assert_eq!(r.ci_wakes(PrChangeKind::CiPassed), 0);
    assert_eq!(
        r.store.get_pr("owner/repo", 1).unwrap().pr.cancelled_checks,
        vec!["build macos-x64"]
    );
}

#[tokio::test]
async fn test_pr_ci_failure_wakes_owner_at_first_failure() {
    let r = PrRig::new();
    r.open(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        rollup: "FAILURE".to_string(),
        checks: Some(vec![
            check("verify", "", "FAILURE"),
            check("build linux", "IN_PROGRESS", ""),
            check("build macos-x64", "", "CANCELLED"),
        ]),
        ..FakePull::default()
    });
    for _ in 0..3 {
        r.pass().await;
    }
    assert_eq!(r.store.ci_finished_events().len(), 1);
    assert_eq!(r.ci_wakes(PrChangeKind::CiFailed), 1);
    assert_eq!(r.stored_ci(), PrCI::Failure);
    r.set_checks(
        "FAILURE",
        vec![
            check("verify", "", "FAILURE"),
            check("build linux", "", "SUCCESS"),
            check("build macos-x64", "", "CANCELLED"),
        ],
    );
    r.pass().await;
    r.pass().await;
    let finished = r.store.ci_finished_events();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].result, PrCI::Failure);
    assert_eq!(r.ci_wakes(PrChangeKind::CiFailed), 1);
    for wake in r.store.tracked_wakes() {
        for change in wake.changes {
            if !change.failed_checks.is_empty() {
                assert_eq!(change.failed_checks, vec!["verify"]);
            }
        }
    }
    assert_eq!(r.stored_ci(), PrCI::Failure);
}

#[tokio::test]
async fn test_pr_ci_with_every_context_cancelled_is_cancelled() {
    let r = PrRig::new();
    r.open(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        rollup: "FAILURE".to_string(),
        checks: Some(vec![
            check("build", "", "CANCELLED"),
            check("test", "", "CANCELLED"),
        ]),
        ..FakePull::default()
    });
    r.pass().await;
    let finished = r.store.ci_finished_events();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].result, PrCI::Cancelled);
    assert_eq!(r.ci_wakes(PrChangeKind::CiCancelled), 1);
}

#[tokio::test]
async fn test_pr_ci_pending_status_context_holds_head() {
    let r = PrRig::new();
    r.open(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        rollup: "SUCCESS".to_string(),
        checks: Some(vec![
            check("build", "", "SUCCESS"),
            FakeCheck {
                name: "ci/external".to_string(),
                conclusion: "PENDING".to_string(),
                status_context: true,
                ..FakeCheck::default()
            },
        ]),
        ..FakePull::default()
    });
    for _ in 0..3 {
        r.pass().await;
    }
    assert!(r.store.ci_finished_events().is_empty());
    assert_eq!(r.stored_ci(), PrCI::Pending);
    r.set_checks(
        "SUCCESS",
        vec![
            check("build", "", "SUCCESS"),
            FakeCheck {
                name: "ci/external".to_string(),
                conclusion: "SUCCESS".to_string(),
                status_context: true,
                ..FakeCheck::default()
            },
        ],
    );
    r.pass().await;
    let finished = r.store.ci_finished_events();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].result, PrCI::Success);
}

#[tokio::test]
async fn test_pr_ci_with_no_context_keeps_its_rules() {
    let cases = [
        (
            FakePull {
                rollup: "SUCCESS".to_string(),
                no_checks: true,
                ..FakePull::default()
            },
            PrCI::None,
        ),
        (
            FakePull {
                rollup: "PENDING".to_string(),
                no_checks: true,
                ..FakePull::default()
            },
            PrCI::Pending,
        ),
        (FakePull::default(), PrCI::None),
    ];
    for (mut pull, want) in cases {
        let r = PrRig::new();
        pull.repo = "owner/repo".to_string();
        pull.number = 1;
        r.open(pull);
        r.pass().await;
        assert!(r.store.ci_finished_events().is_empty());
        assert_eq!(r.stored_ci(), want);
    }
}

#[tokio::test]
async fn test_pr_ci_truncated_read_stays_pending() {
    let checks: Vec<FakeCheck> = (0..50)
        .map(|i| check(&format!("check-{i}"), "", "SUCCESS"))
        .collect();
    for rollup in ["SUCCESS", "FAILURE", "PENDING"] {
        let r = PrRig::new();
        r.open(FakePull {
            repo: "owner/repo".to_string(),
            number: 1,
            rollup: rollup.to_string(),
            checks: Some(checks.clone()),
            total: 120,
            ..FakePull::default()
        });
        r.pass().await;
        assert_eq!(r.stored_ci(), PrCI::Pending);
        assert!(r.store.ci_finished_events().is_empty());
    }
}
