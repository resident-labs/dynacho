use serde_json::{Value, json};

use crate::rest::{classify, normalise};

type Row = (&'static str, &'static str, &'static str, &'static str);

fn check(rows: &[Row]) {
    for (method, path, body, want) in rows {
        let path = match *path {
            "" => "/repos/o/r".to_owned(),
            p if p.starts_with('/') => p.to_owned(),
            p => format!("/repos/o/r/{p}"),
        };
        let body: Value = serde_json::from_str(body).unwrap();
        let norm = normalise(method, &path, &Value::Null, &body).unwrap();
        assert_eq!(classify(&norm, "worker").group, *want, "{method} {path}");
    }
}

#[test]
fn reads_have_their_rows() {
    check(&[
        ("GET", "pulls", "null", "read"),
        ("GET", "/user", "null", "read-other"),
        ("GET", "/search/issues", "null", "read-other"),
        ("GET", "/orgs/o", "null", "read-other"),
        ("GET", "/notifications", "null", "read-other"),
        ("GET", "/graphql", "null", "other"),
    ]);
}

#[test]
fn pr_opens_are_told_apart_by_head() {
    check(&[
        (
            "POST",
            "pulls",
            r#"{"head":"worker"}"#,
            "pr-open-own-branch",
        ),
        (
            "POST",
            "pulls",
            r#"{"head":"worker-fix"}"#,
            "pr-open-own-branch",
        ),
        ("POST", "pulls", r#"{"head":"workers"}"#, "pr-open"),
        ("POST", "pulls", r#"{"head":"fork:worker"}"#, "pr-open"),
    ]);
}

#[test]
fn comments_have_their_rows() {
    check(&[
        ("POST", "issues/1/comments", r#"{"body":"x"}"#, "comment"),
        ("POST", "pulls/1/comments", r#"{"body":"x"}"#, "comment"),
        (
            "POST",
            "pulls/1/comments/4/replies",
            r#"{"body":"x"}"#,
            "comment",
        ),
        ("PATCH", "issues/comments/9", r#"{"body":"x"}"#, "comment"),
        ("PATCH", "pulls/comments/9", r#"{"body":"x"}"#, "comment"),
    ]);
}

#[test]
fn reviews_are_classed_by_their_event() {
    check(&[
        (
            "POST",
            "pulls/1/reviews",
            r#"{"event":"COMMENT"}"#,
            "comment",
        ),
        (
            "POST",
            "pulls/1/reviews",
            r#"{"event":"REQUEST_CHANGES"}"#,
            "review-changes",
        ),
        (
            "POST",
            "pulls/1/reviews/5/events",
            r#"{"event":"REQUEST_CHANGES"}"#,
            "review-changes",
        ),
        (
            "POST",
            "pulls/1/reviews/5/events",
            r#"{"event":"COMMENT"}"#,
            "comment",
        ),
        (
            "POST",
            "pulls/1/reviews",
            r#"{"event":"APPROVE"}"#,
            "approve",
        ),
        ("POST", "pulls/1/reviews", "{}", "other"),
        (
            "PUT",
            "pulls/1/reviews/5/dismissals",
            r#"{"message":"x"}"#,
            "other",
        ),
    ]);
}

#[test]
fn edits_and_closes_have_their_rows() {
    check(&[
        (
            "POST",
            "pulls/1/requested_reviewers",
            r#"{"reviewers":[]}"#,
            "edit",
        ),
        (
            "DELETE",
            "pulls/1/requested_reviewers",
            r#"{"reviewers":[]}"#,
            "edit",
        ),
        (
            "PATCH",
            "issues/3",
            r#"{"title":"t","labels":["a"]}"#,
            "edit",
        ),
        ("PATCH", "pulls/3", r#"{"draft":true}"#, "edit"),
        ("PATCH", "issues/3", r#"{"locked":true}"#, "other"),
        ("POST", "issues/3/labels", r#"{"labels":["a"]}"#, "edit"),
        ("DELETE", "issues/3/labels/bug", "null", "edit"),
        ("POST", "issues", r#"{"title":"t"}"#, "edit"),
        ("PATCH", "issues/3", r#"{"state":"closed"}"#, "close"),
        ("PATCH", "pulls/3", r#"{"base":"dev","title":"t"}"#, "close"),
    ]);
}

#[test]
fn merges_contents_and_branches_have_their_rows() {
    check(&[
        (
            "PUT",
            "pulls/3/merge",
            r#"{"merge_method":"squash"}"#,
            "merge",
        ),
        ("POST", "merges", r#"{"base":"a","head":"b"}"#, "merge"),
        (
            "PUT",
            "contents/a/b.txt",
            r#"{"message":"m","content":"eA=="}"#,
            "contents",
        ),
        ("POST", "git/blobs", r#"{"content":"x"}"#, "contents"),
        ("POST", "git/trees", r#"{"tree":[]}"#, "contents"),
        ("POST", "git/commits", r#"{"message":"m"}"#, "contents"),
        (
            "POST",
            "git/refs",
            r#"{"ref":"refs/heads/x","sha":"1"}"#,
            "branch",
        ),
        ("PATCH", "git/refs/heads/x", r#"{"sha":"1"}"#, "branch"),
        ("PUT", "pulls/3/update-branch", "{}", "branch"),
    ]);
}

#[test]
fn deletes_releases_actions_projects_and_other_have_their_rows() {
    check(&[
        ("DELETE", "git/refs/heads/x", "null", "delete"),
        ("DELETE", "contents/a.txt", r#"{"message":"m"}"#, "delete"),
        ("DELETE", "", "null", "delete"),
        ("DELETE", "/user/keys/1", "null", "delete"),
        ("POST", "releases", r#"{"tag_name":"v1"}"#, "release"),
        ("PATCH", "releases/1", r#"{"name":"n"}"#, "release"),
        (
            "POST",
            "actions/workflows/1/dispatches",
            r#"{"ref":"main"}"#,
            "actions",
        ),
        ("POST", "/orgs/o/projectsV2/1/items", "{}", "projects"),
        ("PATCH", "/users/o/projectsV2/1", "{}", "projects"),
    ]);
}

#[test]
fn anything_else_and_unreadable_bodies_are_other() {
    check(&[
        ("PATCH", "", r#"{"private":false}"#, "other"),
        ("POST", "hooks", "{}", "other"),
        ("PUT", "collaborators/x", "{}", "other"),
        (
            "POST",
            "/graphql",
            r#"{"query":"{ viewer { login } }"}"#,
            "other",
        ),
        ("POST", "issues/1/comments", "[1]", "other"),
        ("POST", "issues/1/comments", r#""text""#, "other"),
    ]);
}

#[test]
fn an_issue_or_pr_number_makes_the_kind_foreign_unless_owned() {
    let norm = normalise(
        "PATCH",
        "/repos/o/r/issues/3",
        &Value::Null,
        &json!({"title": "t"}),
    )
    .unwrap();
    let class = classify(&norm, "worker");
    assert_eq!(class.number, Some(3));
    assert_eq!(class.kind(true), "github.edit");
    assert_eq!(class.kind(false), "github.edit.foreign");
    let open = normalise(
        "POST",
        "/repos/o/r/issues",
        &Value::Null,
        &json!({"title": "t"}),
    )
    .unwrap();
    assert_eq!(classify(&open, "worker").kind(false), "github.edit");
}

#[test]
fn normalising_refuses_the_traps() {
    let bad = [
        "repos/o/r",
        "/repos/o/r?x=1",
        "/repos/o/r#frag",
        "https://api.github.com/repos/o/r",
        "//evil.example/repos/o/r",
        "/repos/o/r/../x",
        "/repos/o/r/./issues",
        "/repos/o/r/",
        "/repos//r",
        "/repos/o/%2e%2e",
        "/repos/o%2fx/r",
        "/repos/o/r/issues%2f1",
        "/repos/o r/x",
        "/repos/ö/r",
        "/repos/o/r/issues/1\\2",
        "/repos/o/r/contents/%2e%2e/x",
        "/repos/o/r/contents/%zz",
        "/repos/o/r/contents/a%2",
    ];
    for path in bad {
        assert!(
            normalise("GET", path, &Value::Null, &Value::Null).is_err(),
            "{path}"
        );
    }
    assert!(normalise("TRACE", "/user", &Value::Null, &Value::Null).is_err());
    assert!(normalise("GET", "/user", &json!({"a": {"b": 1}}), &Value::Null).is_err());
}

#[test]
fn normalising_lowercases_names_and_keeps_contents_escapes() {
    let norm = normalise(
        "get",
        "/repos/Owner/Repo/pulls",
        &json!({"per_page": 5, "q": "a b"}),
        &Value::Null,
    )
    .unwrap();
    assert_eq!(norm.method, "GET");
    assert_eq!(norm.path, "/repos/owner/repo/pulls");
    assert_eq!(norm.target(), "/repos/owner/repo/pulls?per_page=5&q=a%20b");
    assert_eq!(norm.repo().as_deref(), Some("owner/repo"));
    let file = normalise(
        "PUT",
        "/repos/o/r/contents/dir/a%20b.txt",
        &Value::Null,
        &json!({}),
    )
    .unwrap();
    assert_eq!(file.path, "/repos/o/r/contents/dir/a%20b.txt");
    let org = normalise("GET", "/orgs/MyOrg", &Value::Null, &Value::Null).unwrap();
    assert_eq!(org.path, "/orgs/myorg");
}
