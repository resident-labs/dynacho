use std::sync::Arc;

use serde::Deserialize;

use crate::ci::{CiRule, GqlRollup, GqlSuites, summarize_ci};
use crate::client::GitHubClient;
use crate::tests::fake_github::{FakeCheck, FakeCommit, FakeGitHub, FakePull, FakeSuite};
use crate::time::{HOUR_MS, MINUTE_MS, SECOND_MS, ymd_ms};
use crate::types::PrCI;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

async fn assert_both_ci(c: &GitHubClient<Arc<FakeGitHub>>, want: PrCI) {
    let pulls = c.read("owner/repo", &[1]).await.unwrap();
    assert_eq!(pulls[&1].ci, want);
    let commits = c
        .commits_ci("owner/repo", &[SHA.to_string()])
        .await
        .unwrap();
    assert_eq!(commits[SHA].result, want);
}

fn check(name: &str, conclusion: &str) -> FakeCheck {
    FakeCheck {
        name: name.to_string(),
        conclusion: conclusion.to_string(),
        ..FakeCheck::default()
    }
}

#[tokio::test]
async fn test_needs_gated_suite_sequence() {
    let server = FakeGitHub::new();
    let c = server.client();
    let early = vec![check("early", "SUCCESS")];
    let mut suite = FakeSuite {
        status: "IN_PROGRESS".to_string(),
        app: "github-actions".to_string(),
        created_at_ms: server.now_ms() - 20 * MINUTE_MS,
        runs: 1,
        ..FakeSuite::default()
    };
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        head: SHA.to_string(),
        ..FakePull::default()
    });
    let steps = [
        ("IN_PROGRESS", early.clone(), PrCI::Pending),
        ("IN_PROGRESS", vec![check("early", "SUCCESS"), check("cancelled early", "CANCELLED")], PrCI::Pending),
        ("IN_PROGRESS", vec![check("early", "SUCCESS"), check("lint", "SUCCESS")], PrCI::Pending),
        (
            "COMPLETED",
            vec![check("early", "SUCCESS"), check("lint", "SUCCESS"), check("verify", "SUCCESS")],
            PrCI::Success,
        ),
    ];
    for (status, checks, want) in steps {
        suite.status = status.to_string();
        server.edit("owner/repo", 1, |p| {
            p.rollup = "SUCCESS".to_string();
            p.checks = Some(checks.clone());
            p.suites = vec![suite.clone()];
        });
        server.set_commit(
            "owner/repo",
            SHA,
            FakeCommit {
                rollup: "SUCCESS".to_string(),
                checks,
                suites: vec![suite.clone()],
                ..FakeCommit::default()
            },
        );
        assert_both_ci(&c, want).await;
    }
}

#[tokio::test]
async fn test_rerun_of_old_suite_does_not_pass_before_jobs_appear() {
    let server = FakeGitHub::new();
    let c = server.client();
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        head: SHA.to_string(),
        ..FakePull::default()
    });
    let green = vec![check("early", "SUCCESS")];
    let steps = [
        ("COMPLETED", "CANCELLED", "CI", "github-actions", vec![check("early", "SUCCESS"), check("verify", "CANCELLED")], 2, PrCI::Cancelled),
        ("QUEUED", "", "CI", "github-actions", green.clone(), 0, PrCI::Pending),
        ("QUEUED", "", "CI", "", green.clone(), 0, PrCI::Pending),
        ("QUEUED", "", "", "github-actions", green.clone(), 0, PrCI::Pending),
        ("IN_PROGRESS", "", "CI", "github-actions", green, 0, PrCI::Pending),
        ("COMPLETED", "SUCCESS", "CI", "github-actions", vec![check("early", "SUCCESS"), check("verify", "SUCCESS")], 2, PrCI::Success),
    ];
    for (status, conclusion, workflow, app, checks, runs, want) in steps {
        let suites = vec![FakeSuite {
            status: status.to_string(),
            conclusion: conclusion.to_string(),
            app: app.to_string(),
            workflow: workflow.to_string(),
            created_at_ms: server.now_ms() - HOUR_MS,
            runs,
            event: String::new(),
        }];
        server.edit("owner/repo", 1, |p| {
            p.rollup = "SUCCESS".to_string();
            p.checks = Some(checks.clone());
            p.suites = suites.clone();
        });
        server.set_commit(
            "owner/repo",
            SHA,
            FakeCommit {
                rollup: "SUCCESS".to_string(),
                checks,
                suites,
                ..FakeCommit::default()
            },
        );
        assert_both_ci(&c, want).await;
    }
}

#[tokio::test]
async fn test_suite_settlement_controls() {
    let cases = [
        (10 * MINUTE_MS + SECOND_MS, 0, "QUEUED", 1, PrCI::Success),
        (9 * MINUTE_MS, 0, "QUEUED", 1, PrCI::Pending),
        (10 * MINUTE_MS, 0, "QUEUED", 1, PrCI::Pending),
        (HOUR_MS, 1, "IN_PROGRESS", 1, PrCI::Pending),
        (HOUR_MS, 0, "IN_PROGRESS", 1, PrCI::Pending),
        (MINUTE_MS, 1, "COMPLETED", 1, PrCI::Success),
        (HOUR_MS, 0, "COMPLETED", 2, PrCI::Pending),
    ];
    for (age, runs, status, total, want) in cases {
        let server = FakeGitHub::new();
        let c = server.client();
        let suites = vec![FakeSuite {
            status: status.to_string(),
            created_at_ms: server.now_ms() - age,
            runs,
            ..FakeSuite::default()
        }];
        let checks = vec![check("early", "SUCCESS")];
        server.add(FakePull {
            repo: "owner/repo".to_string(),
            number: 1,
            head: SHA.to_string(),
            rollup: "SUCCESS".to_string(),
            checks: Some(checks.clone()),
            suites: suites.clone(),
            suite_total: total,
            ..FakePull::default()
        });
        server.set_commit(
            "owner/repo",
            SHA,
            FakeCommit {
                rollup: "SUCCESS".to_string(),
                checks,
                suites,
                suite_total: total,
                ..FakeCommit::default()
            },
        );
        assert_both_ci(&c, want).await;
    }
}

fn completed_suite(conclusion: &str, workflow: &str, runs: usize, created_at_ms: i64) -> FakeSuite {
    FakeSuite {
        status: "COMPLETED".to_string(),
        conclusion: conclusion.to_string(),
        app: "github-actions".to_string(),
        created_at_ms,
        runs,
        workflow: workflow.to_string(),
        event: String::new(),
    }
}

#[tokio::test]
async fn test_failed_suite_fails_ci_when_contexts_read_green() {
    let server = FakeGitHub::new();
    let c = server.client();
    let now = server.now_ms();
    let checks = vec![
        check("book", "SUCCESS"),
        check("lint", "SKIPPED"),
        check("verify", "SKIPPED"),
    ];
    let suites = vec![
        completed_suite("SUCCESS", "modding-book", 1, now),
        completed_suite("FAILURE", "dyna-checks", 2, now),
        completed_suite("FAILURE", "launcher-windows-check", 0, now),
        FakeSuite {
            status: "QUEUED".to_string(),
            app: "greptile-apps".to_string(),
            created_at_ms: now - HOUR_MS,
            ..FakeSuite::default()
        },
    ];
    server.add(FakePull {
        repo: "owner/repo".to_string(),
        number: 1,
        head: SHA.to_string(),
        rollup: "SUCCESS".to_string(),
        checks: Some(checks.clone()),
        suites: suites.clone(),
        ..FakePull::default()
    });
    server.set_commit(
        "owner/repo",
        SHA,
        FakeCommit {
            rollup: "SUCCESS".to_string(),
            checks,
            suites,
            ..FakeCommit::default()
        },
    );
    assert_both_ci(&c, PrCI::Failure).await;
    let pulls = c.read("owner/repo", &[1]).await.unwrap();
    assert_eq!(
        pulls[&1].failed_checks,
        vec![
            "dyna-checks (workflow run failed)",
            "launcher-windows-check (workflow run failed)",
        ]
    );
}

#[derive(Deserialize)]
struct PartialAnswer {
    suites: GqlSuites,
    rollup: Option<GqlRollup>,
}

#[test]
fn test_ci_summary_does_not_settle_partial_pages() {
    let cases = [
        r#"{"suites":{"totalCount":0,"pageInfo":{"hasNextPage":true}},"rollup":{"state":"SUCCESS","contexts":{"totalCount":1,"nodes":[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"}]}}}"#,
        r#"{"suites":{},"rollup":{"state":"SUCCESS","contexts":{"totalCount":1,"pageInfo":{"hasNextPage":true},"nodes":[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"}]}}}"#,
        r#"{"suites":{},"rollup":{"state":"SUCCESS","contexts":{"totalCount":2,"nodes":[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"}]}}}"#,
    ];
    let now = ymd_ms(2026, 11, 1, 12, 0);
    for raw in cases {
        let answer: PartialAnswer = serde_json::from_str(raw).unwrap();
        for rule in [CiRule::PullHead, CiRule::MainHead] {
            let (got, _) = summarize_ci(answer.rollup.as_ref(), &answer.suites, rule, 0, now);
            assert_eq!(got, PrCI::Pending);
        }
    }
}

#[test]
fn test_visible_failure_settles_incomplete_ci() {
    let now = ymd_ms(2026, 11, 1, 12, 0);
    let suites: GqlSuites =
        serde_json::from_str(r#"{"totalCount":2,"nodes":[{"status":"IN_PROGRESS"}]}"#).unwrap();
    for typ in ["CheckRun", "StatusContext"] {
        for truncated in [false, true] {
            let raw = format!(
                r#"{{"state":"FAILURE","contexts":{{"totalCount":2,"nodes":[{{"__typename":"CheckRun","name":"gate","status":"IN_PROGRESS"}},{{"__typename":"{typ}","name":"lint","context":"lint","status":"COMPLETED","conclusion":"FAILURE","state":"ERROR"}}]}}}}"#
            );
            let mut rollup: GqlRollup = serde_json::from_str(&raw).unwrap();
            rollup.contexts.page_info.has_next_page = truncated;
            for rule in [CiRule::PullHead, CiRule::MainHead] {
                let (got, names) = summarize_ci(Some(&rollup), &suites, rule, 0, now);
                assert_eq!(got, PrCI::Failure);
                assert_eq!(names, vec!["lint".to_string()]);
            }
        }
    }
}

#[test]
fn test_empty_failure_rollup_waits_for_pending_suite() {
    let now = ymd_ms(2026, 11, 1, 12, 0);
    let suites: GqlSuites =
        serde_json::from_str(r#"{"totalCount":1,"nodes":[{"status":"IN_PROGRESS"}]}"#).unwrap();
    for state in ["FAILURE", "ERROR"] {
        let rollup = GqlRollup {
            state: state.to_string(),
            ..GqlRollup::default()
        };
        for rule in [CiRule::PullHead, CiRule::MainHead] {
            assert_eq!(summarize_ci(Some(&rollup), &suites, rule, 0, now).0, PrCI::Pending);
        }
    }
}

#[test]
fn test_failed_suite_overrides_empty_aggregate_and_pending_suites() {
    let now = ymd_ms(2026, 11, 1, 12, 0);
    let cases = [
        r#"{"totalCount":2,"nodes":[{"status":"IN_PROGRESS"},{"status":"COMPLETED","conclusion":"FAILURE","app":{"slug":"actions"}}]}"#,
        r#"{"totalCount":2,"pageInfo":{"hasNextPage":true},"nodes":[{"status":"COMPLETED","conclusion":"FAILURE","app":{"slug":"actions"}}]}"#,
    ];
    for raw in cases {
        let suites: GqlSuites = serde_json::from_str(raw).unwrap();
        for state in ["FAILURE", "ERROR"] {
            let rollup = GqlRollup {
                state: state.to_string(),
                ..GqlRollup::default()
            };
            for rule in [CiRule::PullHead, CiRule::MainHead] {
                let (got, names) = summarize_ci(Some(&rollup), &suites, rule, 0, now);
                assert_eq!(got, PrCI::Failure);
                assert_eq!(names, vec!["actions (workflow run failed)".to_string()]);
            }
        }
    }
}

fn event_check(name: &str, status: &str, conclusion: &str, event: &str) -> FakeCheck {
    FakeCheck {
        name: name.to_string(),
        status: status.to_string(),
        conclusion: conclusion.to_string(),
        event: event.to_string(),
        ..FakeCheck::default()
    }
}

#[tokio::test]
async fn test_main_ci_leaves_out_dispatched_runs() {
    let server = FakeGitHub::new();
    let c = server.client();
    let push = event_check("build", "", "SUCCESS", "push");
    let gate = event_check("gate pr 7", "", "FAILURE", "workflow_dispatch");
    let suites = vec![
        completed_suite("SUCCESS", "ci", 1, 0),
        FakeSuite {
            event: "workflow_dispatch".to_string(),
            ..completed_suite("FAILURE", "dyna-ci", 1, 0)
        },
    ];
    let steps = [
        (vec![push.clone(), gate.clone()], PrCI::Success),
        (vec![gate.clone()], PrCI::None),
        (vec![event_check("build", "", "FAILURE", "push"), gate.clone()], PrCI::Failure),
        (vec![push.clone(), gate.clone(), event_check("deploy", "", "FAILURE", "workflow_run")], PrCI::Failure),
        (vec![push.clone(), gate.clone(), event_check("deploy", "IN_PROGRESS", "", "workflow_run")], PrCI::Pending),
        (vec![push.clone(), event_check("nightly", "", "FAILURE", "schedule")], PrCI::Failure),
        (vec![push, event_check("gate pr 7", "", "FAILURE", "repository_dispatch")], PrCI::Success),
    ];
    for (checks, want) in steps {
        server.set_commit(
            "owner/repo",
            SHA,
            FakeCommit {
                rollup: "FAILURE".to_string(),
                checks,
                suites: suites.clone(),
                ..FakeCommit::default()
            },
        );
        let commits = c
            .commits_ci("owner/repo", &[SHA.to_string()])
            .await
            .unwrap();
        let got = &commits[SHA];
        assert_eq!(got.result, want);
        assert!(!got.runs.iter().any(|r| r.name == gate.name));
    }
}

#[tokio::test]
async fn test_only_skipped_checks_are_no_ci() {
    let steps = [
        (vec![check("Proof", "SKIPPED")], PrCI::None),
        (vec![check("Proof", "SKIPPED"), check("build", "SUCCESS")], PrCI::Success),
        (vec![check("Proof", "SKIPPED"), check("scan", "NEUTRAL")], PrCI::Success),
    ];
    for (checks, want) in steps {
        let server = FakeGitHub::new();
        let c = server.client();
        let suites = vec![FakeSuite {
            status: "COMPLETED".to_string(),
            conclusion: "SKIPPED".to_string(),
            app: "github-actions".to_string(),
            workflow: "proof".to_string(),
            created_at_ms: server.now_ms(),
            runs: 1,
            event: String::new(),
        }];
        server.add(FakePull {
            repo: "owner/repo".to_string(),
            number: 1,
            head: SHA.to_string(),
            rollup: "SUCCESS".to_string(),
            checks: Some(checks.clone()),
            suites: suites.clone(),
            ..FakePull::default()
        });
        server.set_commit(
            "owner/repo",
            SHA,
            FakeCommit {
                rollup: "SUCCESS".to_string(),
                checks,
                suites,
                ..FakeCommit::default()
            },
        );
        assert_both_ci(&c, want).await;
    }
}
