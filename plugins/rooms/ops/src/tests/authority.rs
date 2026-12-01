use super::*;
use crate::authority::{covers, valid_pattern};

fn link(host: &FakeHost, session: &str, payload: Value) -> Result<Value, HostError> {
    call(
        host,
        "link_op",
        json!({"session_id": session, "room_id": "r1", "payload": payload}),
    )
}

fn grant(host: &FakeHost, by: &str, to: &str, kinds: &[&str]) -> Result<Value, HostError> {
    link(
        host,
        by,
        json!({"action": "grant", "session": to, "kinds": kinds}),
    )
}

fn patterns(host: &FakeHost, session: &str) -> Vec<String> {
    let res = link(
        host,
        "root",
        json!({"action": "authority", "session": session}),
    )
    .unwrap();
    serde_json::from_value(res["patterns"].clone()).unwrap()
}

#[test]
fn kind_grammar() {
    assert!(covers("github.edit", "github.edit"));
    assert!(!covers("github.edit", "github.edit.foreign"));
    assert!(covers("github.edit.*", "github.edit.foreign"));
    assert!(!covers("github.edit.*", "github.edit"));
    assert!(covers("github.*", "github.edit.foreign"));
    assert!(covers("*", "anything.at.all"));
    assert!(!covers("github.ed*", "github.edit"));
    assert!(valid_pattern("*") && valid_pattern("a.b.*") && valid_pattern("a.b"));
    assert!(
        !valid_pattern("a.*.b")
            && !valid_pattern("a.b*")
            && !valid_pattern("a..b")
            && !valid_pattern("")
    );
}

#[test]
fn grants_stay_inside_the_granters_subtree_and_holdings() {
    let host = FakeHost::default();
    assert_eq!(
        grant(&host, "worker", "sibling", &["github.edit"])
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        grant(&host, "lead", "worker", &["github.edit"])
            .unwrap_err()
            .code,
        "forbidden"
    );
    grant(&host, "root", "lead", &["github.edit"]).unwrap();
    assert_eq!(
        grant(&host, "lead", "worker", &["github.*"])
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        grant(&host, "lead", "root", &["github.edit"])
            .unwrap_err()
            .code,
        "invalid_input"
    );
    grant(&host, "lead", "worker", &["github.edit"]).unwrap();
    assert_eq!(patterns(&host, "worker"), vec!["github.edit".to_owned()]);
    assert_eq!(
        grant(&host, "worker", "sibling", &["github.edit"])
            .unwrap_err()
            .code,
        "forbidden"
    );
}

#[test]
fn revoking_a_leads_grant_ends_the_grants_below_it() {
    let host = FakeHost::default();
    grant(&host, "root", "lead", &["github.edit"]).unwrap();
    grant(&host, "lead", "worker", &["github.edit"]).unwrap();
    link(
        &host,
        "root",
        json!({"action": "revoke", "session": "lead", "kinds": ["github.edit"]}),
    )
    .unwrap();
    assert!(patterns(&host, "lead").is_empty());
    assert!(patterns(&host, "worker").is_empty());
}

#[test]
fn only_the_granter_or_someone_above_revokes() {
    let host = FakeHost::default();
    grant(&host, "root", "lead", &["github.edit"]).unwrap();
    grant(&host, "lead", "worker", &["github.edit"]).unwrap();
    let revoke = json!({"action": "revoke", "session": "worker", "kinds": ["github.edit"]});
    assert_eq!(
        link(&host, "sibling", revoke.clone()).unwrap_err().code,
        "forbidden"
    );
    link(&host, "lead", revoke).unwrap();
    assert!(patterns(&host, "worker").is_empty());
}

#[test]
fn a_moved_session_loses_the_grant() {
    let host = FakeHost::default();
    grant(&host, "root", "lead", &["github.edit"]).unwrap();
    grant(&host, "lead", "worker", &["github.edit"]).unwrap();
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "root", "parent": null, "state": "open"}}),
        json!({"session": {"id": "lead", "parent": "root", "state": "open"}}),
        json!({"session": {"id": "sibling", "parent": "lead", "state": "open"}}),
        json!({"session": {"id": "worker", "parent": "root", "state": "open"}}),
    ];
    assert!(patterns(&host, "worker").is_empty());
}
