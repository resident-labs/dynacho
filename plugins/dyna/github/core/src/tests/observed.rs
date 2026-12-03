use crate::ci::GqlPull;
use crate::compare::{CompareContext, compare_pr};
use crate::time::ymd_ms;
use crate::types::{PrCI, PrChangeKind, PrMerge, PrReview, PrState, PrSummary, TrackedPr};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const DISCLOSURE: &str = "> 🤖 Review by Aria's agent swarm, Dyna, not by Aria.\n";

fn pull_json(rollup: &str, review_decision: &str, comments: &str) -> GqlPull {
    let raw = format!(
        r#"{{"number":1,"state":"OPEN","headRefOid":"{SHA}","reviewDecision":{review_decision},"commits":{{"nodes":[{{"commit":{{"oid":"{SHA}","statusCheckRollup":{rollup}}}}}]}},"comments":{{"nodes":[{comments}]}}}}"#
    );
    serde_json::from_str(&raw).unwrap()
}

fn json_comment(author: &str, body: &str) -> String {
    let text = serde_json::to_string(body).unwrap();
    format!(r#"{{"body":{text},"author":{{"login":"{author}"}}}}"#)
}

fn json_timed_comment(author: &str, verdict: &str, minute: u32) -> String {
    let text = serde_json::to_string(&format!("{DISCLOSURE}**Verdict: {verdict}**")).unwrap();
    format!(
        r#"{{"body":{text},"author":{{"login":"{author}"}},"createdAt":"2026-11-03T10:{minute:02}:00Z","lastEditedAt":null}}"#
    )
}

fn json_review(author: &str, state: &str, verdict: &str, submitted: &str, edited: &str) -> String {
    let text = serde_json::to_string(&format!("{DISCLOSURE}**Verdict: {verdict}**")).unwrap();
    format!(
        r#"{{"fullDatabaseId":"1","state":"{state}","body":{text},"url":"u","author":{{"login":"{author}"}},"submittedAt":{submitted},"lastEditedAt":{edited}}}"#
    )
}

#[test]
fn test_empty_rollup_is_no_checks_not_a_pass() {
    let cases = [
        ("null", PrCI::None),
        (r#"{"state":"SUCCESS","contexts":{"nodes":[]}}"#, PrCI::None),
        (
            r#"{"state":"SUCCESS","contexts":{"nodes":[{"__typename":"CheckRun","name":"lint","status":"COMPLETED","conclusion":"SUCCESS"}]}}"#,
            PrCI::Success,
        ),
        (r#"{"state":"PENDING","contexts":{"nodes":[]}}"#, PrCI::Pending),
    ];
    for (rollup, want) in cases {
        assert_eq!(pull_json(rollup, "null", "").observed("me", 0).ci, want);
    }
}

#[test]
fn test_rollup_of_earlier_head_is_pending_for_new_one() {
    let mut pull = pull_json(
        r#"{"state":"SUCCESS","contexts":{"nodes":[{"__typename":"CheckRun","name":"lint","status":"COMPLETED","conclusion":"SUCCESS"}]}}"#,
        "null",
        "",
    );
    pull.commits.nodes[0].commit.oid = "deadbeef".to_string();
    assert_eq!(pull.observed("me", 0).ci, PrCI::Pending);
}

#[test]
fn test_verdict_comment_at_head_from_viewer_is_review() {
    let short = &SHA[..12];
    let approved = json_comment("me", &format!("{DISCLOSURE}**Verdict: Approved at {short}**\nfine"));
    let cases = [
        ("null", approved.clone(), PrReview::Approved),
        ("null", json_comment("me", &format!("{DISCLOSURE}**Verdict: Approved at {SHA}**")), PrReview::Approved),
        ("null", json_comment("me", &format!("{DISCLOSURE}**Verdict: Approved at deadbeefcafe**")), PrReview::None),
        ("null", json_comment("stranger", &format!("{DISCLOSURE}**Verdict: Approved at {short}**")), PrReview::None),
        ("null", json_comment("me", &format!("**Verdict: Approved at {short}**")), PrReview::None),
        ("null", json_comment("me", &format!("{DISCLOSURE}**Verdict: Approved at 0123**")), PrReview::None),
        ("null", json_comment("me", &format!("{DISCLOSURE}**Verdict: Changes requested at {short}**")), PrReview::ChangesRequested),
        (
            "null",
            format!("{approved},{}", json_comment("me", &format!("{DISCLOSURE}**Verdict: Changes requested at {short}**"))),
            PrReview::ChangesRequested,
        ),
        ("\"REVIEW_REQUIRED\"", approved.clone(), PrReview::Approved),
        ("\"CHANGES_REQUESTED\"", approved, PrReview::ChangesRequested),
        ("\"APPROVED\"", String::new(), PrReview::Approved),
    ];
    for (decision, comments, want) in cases {
        assert_eq!(
            pull_json("null", decision, &comments).observed("me", 0).review,
            want
        );
    }
}

#[test]
fn test_verdict_in_review_body_is_review_too() {
    let q = |m: u32| format!("\"2026-11-03T10:{m:02}:00Z\"");
    let approved = format!("Approved at {SHA}");
    let changes = format!("Changes requested at {SHA}");
    let cases = [
        (String::new(), json_review("me", "COMMENTED", &approved, &q(1), "null"), PrReview::Approved),
        (String::new(), json_review("me", "COMMENTED", "Approved at deadbeefcafe", &q(1), "null"), PrReview::None),
        (String::new(), json_review("stranger", "COMMENTED", &approved, &q(1), "null"), PrReview::None),
        (String::new(), json_review("me", "COMMENTED", &format!("Approved at {}", &SHA[..7]), &q(1), "null"), PrReview::None),
        (String::new(), json_review("me", "PENDING", &approved, "null", "null"), PrReview::None),
        (String::new(), json_review("me", "COMMENTED", &approved, &q(1), &q(5)), PrReview::Approved),
        (String::new(), json_review("me", "COMMENTED", "Approved at deadbeefcafe", &q(1), &q(5)), PrReview::None),
        (json_timed_comment("me", &approved, 1), json_review("me", "COMMENTED", &changes, &q(2), "null"), PrReview::ChangesRequested),
        (json_timed_comment("me", &changes, 3), json_review("me", "COMMENTED", &approved, &q(2), "null"), PrReview::ChangesRequested),
        (json_timed_comment("me", &changes, 1), json_review("me", "COMMENTED", &approved, &q(2), "null"), PrReview::Approved),
        (
            json_timed_comment("me", &changes, 3),
            format!(
                "{},{}",
                json_review("me", "COMMENTED", &changes, &q(1), &q(4)),
                json_review("me", "COMMENTED", &approved, &q(2), &q(5))
            ),
            PrReview::Approved,
        ),
    ];
    for (comments, reviews, want) in cases {
        let mut pull = pull_json("null", "null", &comments);
        pull.reviews = serde_json::from_str(&format!(r#"{{"nodes":[{reviews}]}}"#)).unwrap();
        assert_eq!(pull.observed("me", 0).review, want);
    }
    let mut pull = pull_json("null", "\"CHANGES_REQUESTED\"", "");
    let r = json_review("me", "COMMENTED", &approved, &q(1), "null");
    pull.reviews = serde_json::from_str(&format!(r#"{{"nodes":[{r}]}}"#)).unwrap();
    assert_eq!(pull.observed("me", 0).review, PrReview::ChangesRequested);
}

#[test]
fn test_own_review_provenance() {
    let at = ymd_ms(2026, 11, 1, 12, 0);
    for author in ["me", "other"] {
        let mut pull = pull_json("null", "\"APPROVED\"", "");
        let raw = format!(
            r#"{{"nodes":[{{"state":"APPROVED","author":{{"login":"{author}"}}}}]}}"#
        );
        pull.latest_opinionated_reviews = serde_json::from_str(&raw).unwrap();
        let seen = pull.observed("me", at);
        assert_eq!(seen.own_review, author == "me");
        let row = TrackedPr {
            pr: PrSummary {
                repo: "owner/repo".to_string(),
                number: 1,
                url: "u".to_string(),
                title: "t".to_string(),
                author: "me".to_string(),
                state: PrState::Open,
                head: "a".to_string(),
                ci: PrCI::None,
                merge: PrMerge::Clean,
                ..PrSummary::default()
            },
            head_repo: "owner/repo".to_string(),
            ..TrackedPr::default()
        };
        let (update, _) = compare_pr(
            &row,
            &[],
            None,
            Some(&seen),
            CompareContext {
                viewer: "me",
                now_ms: at,
            },
        );
        let own = update
            .change
            .unwrap()
            .own_kinds
            .contains(&PrChangeKind::Approved);
        assert_eq!(own, author == "me");
    }
}

#[test]
fn test_gql_pull_deserializes_explicit_null_fields() {
    let raw = format!(
        r#"{{"number":7,"state":"OPEN","merged":false,"headRefOid":"{SHA}","commits":{{"nodes":[{{"commit":{{"oid":"{SHA}","checkSuites":{{"totalCount":1,"nodes":[{{"status":"IN_PROGRESS","conclusion":null,"app":null,"createdAt":"2026-11-01T12:00:00Z","checkRuns":{{"totalCount":1}}}}]}},"statusCheckRollup":{{"state":"PENDING","contexts":{{"totalCount":1,"nodes":[{{"__typename":"CheckRun","name":"build","status":"IN_PROGRESS","conclusion":null,"detailsUrl":null,"targetUrl":null,"checkSuite":null}}]}}}}}}}}]}},"reviews":{{"nodes":[{{"fullDatabaseId":null,"state":"COMMENTED","body":"hi","url":"u","author":null,"submittedAt":"2026-11-01T12:00:00Z","lastEditedAt":null}}]}},"comments":{{"nodes":[]}}}}"#
    );
    let pull: GqlPull = serde_json::from_str(&raw).unwrap();
    let seen = pull.observed("me", ymd_ms(2026, 11, 1, 12, 0));
    assert_eq!(seen.ci, PrCI::Pending);
    assert_eq!(seen.reviews.len(), 1);
    assert_eq!(seen.reviews[0].id, 0);
}

#[test]
fn test_merge_state_preserves_github_states_independently_of_ci() {
    let fail = r#"{"state":"FAILURE","contexts":{"nodes":[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"FAILURE"}]}}"#;
    let pass = r#"{"state":"SUCCESS","contexts":{"nodes":[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}]}}"#;
    let pending = r#"{"state":"PENDING","contexts":{"nodes":[{"__typename":"CheckRun","name":"ci","status":"IN_PROGRESS","conclusion":null}]}}"#;
    let cases = [
        ("MERGEABLE", "UNSTABLE", fail, PrCI::Failure, PrMerge::Unstable),
        ("MERGEABLE", "CLEAN", fail, PrCI::Failure, PrMerge::Clean),
        ("MERGEABLE", "HAS_HOOKS", fail, PrCI::Failure, PrMerge::Clean),
        ("MERGEABLE", "BLOCKED", fail, PrCI::Failure, PrMerge::Blocked),
        ("MERGEABLE", "BEHIND", pass, PrCI::Success, PrMerge::Behind),
        ("MERGEABLE", "DRAFT", pass, PrCI::Success, PrMerge::Draft),
        ("CONFLICTING", "DIRTY", fail, PrCI::Failure, PrMerge::Conflict),
        ("MERGEABLE", "UNKNOWN", pending, PrCI::Pending, PrMerge::Unknown),
        ("MERGEABLE", "CLEAN", pass, PrCI::Success, PrMerge::Clean),
    ];
    for (mergeable, merge_state, rollup, want_ci, want_merge) in cases {
        let mut pull = pull_json(rollup, "null", "");
        pull.head_ref_name = "feat-branch".to_string();
        pull.mergeable = mergeable.to_string();
        pull.merge_state_status = merge_state.to_string();
        let seen = pull.observed("me", 0);
        assert_eq!(seen.head_branch, "feat-branch");
        assert_eq!(seen.ci, want_ci, "{mergeable}/{merge_state}");
        assert_eq!(seen.merge, want_merge, "{mergeable}/{merge_state}");
    }
}
