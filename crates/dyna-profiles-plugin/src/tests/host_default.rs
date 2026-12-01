use serde_json::json;

use super::{FakeHost, call, edit, seed};
use crate::manifest::{EDIT_KIND, OPS_SERVICE, SERVICE};

#[test]
fn a_room_without_its_own_default_uses_the_host_default() {
    let host = FakeHost::new();
    seed(&host);
    let missing = call(&host, "set_host_default", json!({ "profile": "nope" })).unwrap_err();
    assert_eq!(missing.code, "profile_not_found");
    call(&host, "set_host_default", json!({ "profile": "opus" })).unwrap();
    let got = call(&host, "get_host_default", json!({})).unwrap();
    assert_eq!(got["profile"], "opus");
    let fresh = call(&host, "get_room_default", json!({ "room_id": "room_new" })).unwrap();
    assert_eq!(fresh["profile"], "opus");
    host.add_session("ses_new", "room_new", "");
    let req = json!({
        "config": { "provider": SERVICE, "model": "ignored" },
        "messages": [{ "role": "user", "content": "hi" }],
        "stream_session_id": "ses_new",
    });
    let res = call(&host, "complete", req).unwrap();
    assert_eq!(res["content"], "from pool");
}

#[test]
fn a_rooms_own_default_wins_over_the_host_default() {
    let host = FakeHost::new();
    seed(&host);
    call(&host, "set_host_default", json!({ "profile": "opus" })).unwrap();
    edit(
        &host,
        json!({ "action": "set_room_default", "profile": "router" }),
    )
    .unwrap();
    let own = call(&host, "get_room_default", json!({ "room_id": "room_1" })).unwrap();
    assert_eq!(own["profile"], "router");
    let other = call(&host, "get_room_default", json!({ "room_id": "room_2" })).unwrap();
    assert_eq!(other["profile"], "opus");
}

#[test]
fn the_host_default_cannot_be_removed_until_it_is_cleared() {
    let host = FakeHost::new();
    seed(&host);
    edit(
        &host,
        json!({ "action": "set_host_default", "profile": "opus" }),
    )
    .unwrap();
    let refused = edit(&host, json!({ "action": "remove", "name": "opus" })).unwrap_err();
    assert_eq!(refused.code, "profile_in_use");
    edit(&host, json!({ "action": "set_host_default" })).unwrap();
    let cleared = call(&host, "get_host_default", json!({})).unwrap();
    assert!(cleared["profile"].is_null());
    let removed = edit(&host, json!({ "action": "remove", "name": "opus" })).unwrap();
    assert_eq!(removed["removed"], true);
}

#[test]
fn the_tools_set_host_default_is_a_profiles_edit_request() {
    let host = FakeHost::new();
    seed(&host);
    host.add_session("ses_root", "room_1", "opus");
    let res = call(
        &host,
        "invoke_tool",
        json!({
            "session_id": "ses_root",
            "tool_name": "profile",
            "arguments": { "action": "set_host_default", "name": "opus" },
        }),
    )
    .unwrap();
    assert_eq!(res["ok"], true, "{res}");
    let submitted = host.calls_to(OPS_SERVICE, "op_submit").remove(0);
    assert_eq!(submitted["kind"], EDIT_KIND);
    assert_eq!(
        submitted["args"],
        json!({ "action": "set_host_default", "profile": "opus" })
    );
    let unset = call(&host, "get_host_default", json!({})).unwrap();
    assert!(unset["profile"].is_null());
}

#[test]
fn a_rooms_default_cannot_be_removed_and_the_refusal_names_the_rooms() {
    let host = FakeHost::new();
    seed(&host);
    edit(
        &host,
        json!({ "action": "set_room_default", "profile": "router" }),
    )
    .unwrap();
    call(
        &host,
        "set_room_default",
        json!({ "room_id": "room_2", "profile": "router" }),
    )
    .unwrap();
    let refused = edit(&host, json!({ "action": "remove", "name": "router" })).unwrap_err();
    assert_eq!(refused.code, "profile_in_use");
    assert!(
        refused.message.contains("room room_1"),
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains("room room_2"),
        "{}",
        refused.message
    );
    edit(&host, json!({ "action": "set_room_default" })).unwrap();
    call(&host, "set_room_default", json!({ "room_id": "room_2" })).unwrap();
    let removed = edit(&host, json!({ "action": "remove", "name": "router" })).unwrap();
    assert_eq!(removed["removed"], true);
}
