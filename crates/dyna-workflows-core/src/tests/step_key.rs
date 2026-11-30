use serde_json::json;

use crate::step_key::{
    StepKeyInput, StepKeyTracker, base_step_key, canonical_json, sha256_hex, strip_lane,
};

#[test]
fn canonical_json_sorts_nested_object_keys() {
    let a = json!({"b": 1, "a": {"z": true, "m": [3, 2, 1]}});
    let b = json!({"a": {"m": [3, 2, 1], "z": true}, "b": 1});
    assert_eq!(canonical_json(&a), canonical_json(&b));
    assert_eq!(canonical_json(&a), r#"{"a":{"m":[3,2,1],"z":true},"b":1}"#);
}

#[test]
fn step_key_ignores_lane_and_distinguishes_profile_parent_and_scope() {
    let payload = json!("review PR #1");
    let opts_a = json!({"worktree": true, "lane": "pr-1"});
    let opts_b = json!({"lane": "pr-2", "worktree": true});
    let key_a = base_step_key(&StepKeyInput {
        op: "agent",
        payload: &payload,
        opts: Some(&opts_a),
        parent: "",
        effective_profile: "sol",
        scope: "",
    });
    let key_b = base_step_key(&StepKeyInput {
        op: "agent",
        payload: &payload,
        opts: Some(&opts_b),
        parent: "",
        effective_profile: "sol",
        scope: "",
    });
    assert_eq!(key_a, key_b);
    assert_eq!(key_a.len(), 64);
    assert_eq!(strip_lane(&opts_a), json!({"worktree": true}));

    let key_scoped = base_step_key(&StepKeyInput {
        op: "agent",
        payload: &payload,
        opts: Some(&opts_a),
        parent: "",
        effective_profile: "sol",
        scope: "event:42",
    });
    assert_ne!(key_a, key_scoped);

    let key_other_profile = base_step_key(&StepKeyInput {
        op: "agent",
        payload: &payload,
        opts: Some(&opts_a),
        parent: "",
        effective_profile: "fast",
        scope: "",
    });
    assert_ne!(key_a, key_other_profile);
}

#[test]
fn tracker_appends_hashed_ordinal_for_duplicate_calls() {
    let payload = json!("echo hi");
    let opts = json!({});
    let input = StepKeyInput {
        op: "run",
        payload: &payload,
        opts: Some(&opts),
        parent: "",
        effective_profile: "",
        scope: "",
    };
    let mut tracker = StepKeyTracker::new();
    let first = tracker.next_key(&input);
    let second = tracker.next_key(&input);
    let third = tracker.next_key(&input);
    assert_eq!(first, base_step_key(&input));
    assert_eq!(second, sha256_hex(format!("{first}#1").as_bytes()));
    assert_eq!(third, sha256_hex(format!("{first}#2").as_bytes()));
    assert_ne!(first, second);
    assert_ne!(second, third);
}
