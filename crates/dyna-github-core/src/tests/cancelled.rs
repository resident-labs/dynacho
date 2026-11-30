use crate::ci::{CiRule, GqlRollup, GqlSuites, summarize_ci};
use crate::time::ymd_ms;
use crate::types::PrCI;

#[test]
fn test_horizon_1807_cancelled() {
    let data = include_str!("../../testdata/horizon1807.json");
    let rollup: GqlRollup = serde_json::from_str(data).unwrap();
    let now = ymd_ms(2026, 11, 1, 12, 0);
    for rule in [CiRule::PullHead, CiRule::MainHead] {
        let (got, names) = summarize_ci(Some(&rollup), &GqlSuites::default(), rule, 0, now);
        assert_eq!(got, PrCI::Cancelled);
        assert_eq!(names, vec!["verify".to_string(), "pool-watch".to_string()]);
    }
}

#[test]
fn test_cancellation_precedence() {
    let cases = [
        ("", "", PrCI::Cancelled, vec!["cancelled"]),
        ("SUCCESS", "COMPLETED", PrCI::Cancelled, vec!["cancelled"]),
        ("FAILURE", "COMPLETED", PrCI::Failure, vec!["other"]),
        ("", "IN_PROGRESS", PrCI::Pending, vec![]),
    ];
    let now = ymd_ms(2026, 11, 1, 12, 0);
    for (conclusion, status, want, want_names) in cases {
        let mut nodes =
            r#"{"__typename":"CheckRun","name":"cancelled","status":"COMPLETED","conclusion":"CANCELLED"}"#
                .to_string();
        if !status.is_empty() {
            nodes.push_str(&format!(
                r#",{{"__typename":"CheckRun","name":"other","status":"{status}","conclusion":"{conclusion}"}}"#
            ));
        }
        let raw = format!(r#"{{"state":"FAILURE","contexts":{{"nodes":[{nodes}]}}}}"#);
        let rollup: GqlRollup = serde_json::from_str(&raw).unwrap();
        let want_vec: Vec<String> = want_names.into_iter().map(str::to_string).collect();
        for rule in [CiRule::MainHead, CiRule::PullHead] {
            let (got, names) = summarize_ci(Some(&rollup), &GqlSuites::default(), rule, 0, now);
            assert_eq!(got, want);
            assert_eq!(names, want_vec);
        }
    }
}

fn suite_node(
    workflow: &str,
    event: &str,
    prs: &str,
    suite_conclusion: &str,
    job: (i64, &str, &str, &str),
) -> String {
    let (run, name, status, conclusion) = job;
    format!(
        r#"{{"__typename":"CheckRun","name":"{name}","status":"{status}","conclusion":"{conclusion}","checkSuite":{{"conclusion":"{suite_conclusion}","matchingPullRequests":{{"nodes":[{prs}]}},"workflowRun":{{"event":"{event}","runNumber":{run},"workflow":{{"id":"{workflow}"}}}}}}}}"#
    )
}

fn pr3107_check(workflow: &str, event: &str, job: (i64, &str, &str, &str)) -> String {
    suite_node(workflow, event, r#"{"number":3107}"#, job.3, job)
}

fn assert_pr3107_case(nodes: &[String], want: PrCI, want_names: &[&str]) {
    let raw = format!(
        r#"{{"state":"FAILURE","contexts":{{"nodes":[{}]}}}}"#,
        nodes.join(",")
    );
    let rollup: GqlRollup = serde_json::from_str(&raw).unwrap();
    let now = ymd_ms(2026, 11, 1, 12, 0);
    let (got, names) = summarize_ci(Some(&rollup), &GqlSuites::default(), CiRule::PullHead, 3107, now);
    let expected: Vec<String> = want_names.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(got, want);
    assert_eq!(names, expected);
}

fn assert_pr3107_replacement_cases(twins: &[String]) {
    let checks = "W_checks";
    let book = "W_book";
    let pr = r#"{"number":3107}"#;
    assert_pr3107_case(twins, PrCI::Success, &[]);
    assert_pr3107_case(&[twins[5].clone(), twins[4].clone()], PrCI::Success, &[]);
    assert_pr3107_case(
        &[twins[4].clone(), pr3107_check(book, "pull_request", (1065, "book", "COMPLETED", "CANCELLED"))],
        PrCI::Cancelled,
        &["book"],
    );
    assert_pr3107_case(
        &[twins[1].clone(), pr3107_check(checks, "pull_request", (2860, "verify", "IN_PROGRESS", ""))],
        PrCI::Pending,
        &[],
    );
    assert_pr3107_case(
        &[pr3107_check(checks, "pull_request", (2859, "verify", "COMPLETED", "FAILURE")), twins[3].clone()],
        PrCI::Failure,
        &["verify"],
    );
    assert_pr3107_case(
        &[twins[1].clone(), pr3107_check(checks, "pull_request", (2860, "verify", "COMPLETED", "FAILURE"))],
        PrCI::Failure,
        &["verify"],
    );
    assert_pr3107_case(
        &[twins[1].clone(), suite_node(checks, "pull_request", pr, "CANCELLED", (2860, "verify", "COMPLETED", "SKIPPED"))],
        PrCI::Cancelled,
        &["verify"],
    );
    assert_pr3107_case(
        &[twins[1].clone(), suite_node(checks, "pull_request", pr, "SUCCESS", (2860, "verify", "COMPLETED", "SKIPPED"))],
        PrCI::None,
        &[],
    );
}

fn assert_pr3107_mismatch_cases(twins: &[String]) {
    let checks = "W_checks";
    let book = "W_book";
    let pr = r#"{"number":3107}"#;
    let other = r#"{"number":3108}"#;
    let both = format!("{pr},{other}");
    let cases = [
        vec![twins[1].clone(), suite_node(checks, "pull_request", other, "SUCCESS", (2860, "verify", "COMPLETED", "SUCCESS"))],
        vec![suite_node(checks, "pull_request", other, "CANCELLED", (2859, "verify", "COMPLETED", "CANCELLED")), suite_node(checks, "pull_request", other, "SUCCESS", (2860, "verify", "COMPLETED", "SUCCESS"))],
        vec![suite_node(checks, "pull_request", &both, "CANCELLED", (2859, "verify", "COMPLETED", "CANCELLED")), suite_node(checks, "pull_request", &both, "SUCCESS", (2860, "verify", "COMPLETED", "SUCCESS"))],
        vec![suite_node(checks, "pull_request", "", "CANCELLED", (2859, "verify", "COMPLETED", "CANCELLED")), suite_node(checks, "pull_request", "", "SUCCESS", (2860, "verify", "COMPLETED", "SUCCESS"))],
        vec![pr3107_check(checks, "schedule", (7, "verify", "COMPLETED", "CANCELLED")), pr3107_check(checks, "schedule", (8, "verify", "COMPLETED", "SKIPPED"))],
        vec![pr3107_check("", "pull_request", (2859, "verify", "COMPLETED", "CANCELLED")), pr3107_check("", "pull_request", (2860, "verify", "COMPLETED", "SUCCESS"))],
        vec![twins[1].clone(), pr3107_check(book, "pull_request", (1065, "verify", "COMPLETED", "SUCCESS"))],
        vec![pr3107_check(checks, "push", (7, "verify", "COMPLETED", "CANCELLED")), twins[3].clone()],
        vec![pr3107_check(checks, "push", (7, "verify", "COMPLETED", "CANCELLED")), pr3107_check(checks, "push", (8, "verify", "COMPLETED", "SUCCESS"))],
    ];
    for nodes in cases {
        assert_pr3107_case(&nodes, PrCI::Cancelled, &["verify"]);
    }
}

#[test]
fn test_later_run_replaces_cancelled_job() {
    let checks = "W_checks";
    let book = "W_book";
    let twins = vec![
        pr3107_check(checks, "pull_request", (2859, "changes", "COMPLETED", "SUCCESS")),
        pr3107_check(checks, "pull_request", (2859, "verify", "COMPLETED", "CANCELLED")),
        pr3107_check(checks, "pull_request", (2860, "changes", "COMPLETED", "SUCCESS")),
        pr3107_check(checks, "pull_request", (2860, "verify", "COMPLETED", "SKIPPED")),
        pr3107_check(book, "pull_request", (1064, "book", "COMPLETED", "CANCELLED")),
        pr3107_check(book, "pull_request", (1065, "book", "COMPLETED", "SUCCESS")),
    ];
    assert_pr3107_replacement_cases(&twins);
    assert_pr3107_mismatch_cases(&twins);
    let raw = format!(
        r#"{{"state":"FAILURE","contexts":{{"nodes":[{}]}}}}"#,
        twins.join(",")
    );
    let rollup: GqlRollup = serde_json::from_str(&raw).unwrap();
    let (got, names) = summarize_ci(
        Some(&rollup),
        &GqlSuites::default(),
        CiRule::MainHead,
        0,
        ymd_ms(2026, 11, 1, 12, 0),
    );
    assert_eq!(got, PrCI::Cancelled);
    assert_eq!(names, vec!["verify".to_string(), "book".to_string()]);
}
