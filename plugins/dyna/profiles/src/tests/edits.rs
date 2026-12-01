use serde_json::json;

use super::{FakeHost, call, edit, profile, seed};

#[test]
fn a_created_profile_is_listed_and_read_back() {
    let host = FakeHost::new();
    seed(&host);
    let listed = call(&host, "list", json!({})).unwrap();
    let names: Vec<&str> = listed["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["opus", "sol"]);
    let got = call(&host, "get", json!({ "name": "opus" })).unwrap();
    assert_eq!(got["profile"]["model"], "claude-opus-4-5");
    assert_eq!(got["profile"]["thinking"], "high");
    assert_eq!(got["profile"]["ratings"]["intelligence"], 9);
}

#[test]
fn each_profile_has_its_own_storage_key() {
    let host = FakeHost::new();
    seed(&host);
    let kv = host.kv.lock().unwrap();
    assert!(kv.contains_key(&("dyna_profiles".to_owned(), "profile:opus".to_owned())));
    assert!(kv.contains_key(&("dyna_profiles".to_owned(), "profile:sol".to_owned())));
}

#[test]
fn creating_an_existing_name_is_refused() {
    let host = FakeHost::new();
    seed(&host);
    let err = edit(
        &host,
        json!({ "action": "create", "profile": profile("opus", "anthropic", "claude-sonnet-4-5") }),
    )
    .unwrap_err();
    assert_eq!(err.code, "profile_exists");
}

#[test]
fn invalid_profiles_are_refused_at_the_boundary() {
    let host = FakeHost::new();
    let mut loud = profile("loud", "anthropic", "claude-opus-4-5");
    loud["ratings"]["taste"] = json!(11);
    let cases = [
        loud,
        profile("bad name", "anthropic", "claude-opus-4-5"),
        profile("plan", "openrouter", "some/model"),
        profile("blank", "anthropic", " "),
    ];
    for case in cases {
        let err = edit(&host, json!({ "action": "create", "profile": case })).unwrap_err();
        assert_eq!(err.code, "invalid_profile");
    }
    assert!(host.kv.lock().unwrap().is_empty());
}

#[test]
fn update_needs_an_existing_profile_and_replaces_it() {
    let host = FakeHost::new();
    let err = edit(
        &host,
        json!({ "action": "update", "profile": profile("opus", "anthropic", "claude-opus-4-5") }),
    )
    .unwrap_err();
    assert_eq!(err.code, "profile_not_found");
    seed(&host);
    edit(
        &host,
        json!({ "action": "update", "profile": profile("opus", "anthropic", "claude-sonnet-4-5") }),
    )
    .unwrap();
    let got = call(&host, "get", json!({ "name": "opus" })).unwrap();
    assert_eq!(got["profile"]["model"], "claude-sonnet-4-5");
}

#[test]
fn remove_reports_whether_the_profile_existed() {
    let host = FakeHost::new();
    seed(&host);
    let first = edit(&host, json!({ "action": "remove", "name": "opus" })).unwrap();
    assert_eq!(first["removed"], true);
    let second = edit(&host, json!({ "action": "remove", "name": "opus" })).unwrap();
    assert_eq!(second["removed"], false);
}

#[test]
fn remove_is_refused_while_an_open_session_uses_the_profile_and_allowed_once_it_is_closed() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_lead", "room_1", "opus");
    host.add_session("ses_old", "room_2", "sol");
    host.set_session_state("ses_old", "closed");
    let refused = edit(&host, json!({ "action": "remove", "name": "opus" })).unwrap_err();
    assert_eq!(refused.code, "profile_in_use");
    assert!(
        refused
            .message
            .contains("open sessions: dyna/ses_lead; move them to another profile with the session tool's set_profile, or close them, first"),
        "{}",
        refused.message
    );
    assert_eq!(
        host.calls_to(
            dyna_session_contracts::SESSION_TREE,
            dyna_session_contracts::METHOD_LIST_NODES,
        )
        .len(),
        1
    );
    let kept = call(&host, "get", json!({ "name": "opus" })).unwrap();
    assert_eq!(kept["profile"]["name"], "opus");
    host.set_session_state("ses_lead", "closed");
    let removed = edit(&host, json!({ "action": "remove", "name": "opus" })).unwrap();
    assert_eq!(removed["removed"], true);
    let closed_only = edit(&host, json!({ "action": "remove", "name": "sol" })).unwrap();
    assert_eq!(closed_only["removed"], true);
}

#[test]
fn legacy_stored_json_with_route_field_decodes_cleanly() {
    let host = FakeHost::new();
    host.kv.lock().unwrap().insert(
        ("dyna_profiles".to_owned(), "profile:legacy".to_owned()),
        json!({
            "name": "legacy",
            "provider": "anthropic",
            "route": "accounts",
            "model": "claude-opus-4-5",
            "description": "from before route removal"
        }),
    );
    let got = call(&host, "get", json!({ "name": "legacy" })).unwrap();
    assert_eq!(got["profile"]["name"], "legacy");
    assert_eq!(got["profile"]["provider"], "anthropic");
    assert_eq!(got["profile"]["model"], "claude-opus-4-5");
    assert!(got["profile"].get("route").is_none());
}
