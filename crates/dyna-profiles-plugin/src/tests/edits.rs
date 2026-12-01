use serde_json::json;

use super::{FakeHost, call, create, edit, profile, seed};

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
    assert_eq!(names, ["opus", "router"]);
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
    assert!(kv.contains_key(&("dyna_profiles".to_owned(), "profile:router".to_owned())));
}

#[test]
fn creating_an_existing_name_is_refused() {
    let host = FakeHost::new();
    seed(&host);
    let err = edit(&host, json!({ "action": "create", "profile": profile("opus", "anthropic", "accounts", "claude-sonnet-4-5") }))
    .unwrap_err();
    assert_eq!(err.code, "profile_exists");
}

#[test]
fn invalid_profiles_are_refused_at_the_boundary() {
    let host = FakeHost::new();
    let mut loud = profile("loud", "anthropic", "accounts", "claude-opus-4-5");
    loud["ratings"]["taste"] = json!(11);
    let cases = [
        loud,
        profile("bad name", "anthropic", "accounts", "claude-opus-4-5"),
        profile("plan", "openrouter", "accounts", "some/model"),
        profile("blank", "anthropic", "api_key", " "),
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
    let err = edit(&host, json!({ "action": "update", "profile": profile("opus", "anthropic", "accounts", "claude-opus-4-5") }))
    .unwrap_err();
    assert_eq!(err.code, "profile_not_found");
    seed(&host);
    edit(
        &host,
        json!({ "action": "update", "profile": profile("opus", "anthropic", "accounts", "claude-sonnet-4-5") }),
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
fn a_room_default_must_name_an_existing_profile_and_can_be_cleared() {
    let host = FakeHost::new();
    let err = edit(
        &host,
        json!({ "action": "set_room_default", "profile": "opus" }),
    )
    .unwrap_err();
    assert_eq!(err.code, "profile_not_found");
    create(
        &host,
        profile("opus", "anthropic", "accounts", "claude-opus-4-5"),
    );
    edit(
        &host,
        json!({ "action": "set_room_default", "profile": "opus" }),
    )
    .unwrap();
    let got = call(&host, "get_room_default", json!({ "room_id": "room_1" })).unwrap();
    assert_eq!(got["profile"], "opus");
    edit(&host, json!({ "action": "set_room_default" })).unwrap();
    let cleared = call(&host, "get_room_default", json!({ "room_id": "room_1" })).unwrap();
    assert!(cleared["profile"].is_null());
}

#[test]
fn the_migration_creates_a_profile_and_room_default_directly() {
    let host = FakeHost::new();
    call(
        &host,
        "create",
        json!({ "profile": profile("default", "anthropic", "accounts", "claude-haiku-4-5") }),
    )
    .unwrap();
    call(
        &host,
        "set_room_default",
        json!({ "room_id": "room_9", "profile": "default" }),
    )
    .unwrap();
    let got = call(&host, "get_room_default", json!({ "room_id": "room_9" })).unwrap();
    assert_eq!(got["profile"], "default");
}
