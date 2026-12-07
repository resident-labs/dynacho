use dyna_accounts_contracts::ACCOUNT_CLEAR_LIMIT;
use nacho_contracts::agent::{LoopCheckpoint, LoopPhase, TurnRes};

use super::*;

const RESTRICTED: &str = "Fixture HTTP 403 restricted";
const AFTER_CLEAR: &str = "A fresh request with marker Peridot-84.";

#[tokio::test]
async fn rooms_exact_acp_account_pin_does_not_fall_back_after_quota() {
    for vendor in [AGY, VIBE] {
        let mut room = SwitchRoom::boot(vendor, true).await;
        prefer_b(&room).await;
        room.pin(A).await;
        room.dm(REFUSED).await;
        assert_terminal_failure(&mut room, vendor.quota_message).await;
        assert_eq!(room.account(A).await.state, "spent");
        assert!(room.account(B).await.rank.is_some());

        room.dm(NEXT).await;
        let held = wait_for_quota_deferral(&room).await;
        assert_eq!(held["provider_id"], vendor.id);
        assert!(held["retry_at_ms"].as_i64().is_some_and(|ms| ms > 0));
        assert_only_refused_a(&room);

        accounts_write(
            &room.host.kernel,
            ACCOUNT_CLEAR_LIMIT,
            json!({"account_id": A}),
        )
        .await;
        room.host
            .kernel
            .emit("dyna.rooms.tick", Payload::empty())
            .await
            .unwrap();
        assert_completed(&room.settled().await, A_ANSWER);
        assert!(quota_deferral(&room).await.is_null());
        assert_exact_pin_resumed(&room);
        room.finish().await;
    }
}

async fn quota_deferral(room: &SwitchRoom) -> Value {
    let result = call(
        &room.host.kernel,
        ROOMS,
        "list_sessions",
        json!({"room_id": room.room_id}),
    )
    .await;
    let sessions = result["sessions"].as_array().unwrap();
    let root = sessions
        .iter()
        .find(|s| s["session"]["id"] == room.sid)
        .unwrap();
    if !root["deferred"].is_null() {
        assert_eq!(
            root["busy"], false,
            "a deferred start has not claimed its work"
        );
    }
    root["deferred"].clone()
}

async fn wait_for_quota_deferral(room: &SwitchRoom) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let deferred = quota_deferral(room).await;
            if !deferred.is_null() {
                return deferred;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the next DM should wait for the exact account")
}

fn assert_exact_pin_resumed(room: &SwitchRoom) {
    assert_eq!(room.launches(), [A, A]);
    assert_eq!(room.switches.count(), 0);
    let frames = room.wire();
    let [_, resumed] = prompts(&frames)[..] else {
        panic!("expected the refused prompt and one resumed prompt: {frames:?}");
    };
    assert_eq!(resumed["account"], A);
    assert_ne!(resumed["params"]["sessionId"], A_HANDLE);
    assert_eq!(prompt_text(resumed).matches(NEXT).count(), 1);
}

#[tokio::test]
async fn rooms_restricted_acp_owner_cannot_be_replaced_on_a_later_request() {
    assert_restriction_holds(AGY, 403, RESTRICTED).await;
}

#[tokio::test]
async fn rooms_account_restriction_blocks_rotation_even_with_quota_rpc_codes() {
    for vendor in [AGY, VIBE] {
        assert_restriction_holds(vendor, vendor.quota_code, "Account verification required").await;
        assert_restriction_holds(vendor, -32603, "ACCOUNT VERIFICATION REQUIRED").await;
        assert_restriction_holds(vendor, vendor.quota_code, "Your account is restricted.").await;
    }
}

async fn assert_restriction_holds(vendor: Vendor, code: i32, message: &str) {
    let mut room = SwitchRoom::boot(vendor, true).await;
    refuse_and_assert_quarantined(&mut room, code, message).await;
    prefer_b(&room).await;
    room.dm(NEXT).await;
    let wait = wait_for_quota_deferral(&room).await;
    assert_eq!(wait["provider_id"], vendor.id);
    assert!(wait["retry_at_ms"].is_null());
    assert_only_refused_a(&room);

    assert_restriction_holds_after_pin(assert_restriction_holds_after_pin(&room, wait)mut room, wait).await;
    room.finish().await;
}

async fn assert_restriction_holds_after_pin(room: assert_restriction_holds_after_pin(room: &SwitchRoommut SwitchRoom, wait: Value) {
    room.pin(B).await;
    room.dm("A further ordinary request marked Opal-10.").await;
    room.quiet().await;
    assert_eq!(quota_deferral(room).await, wait);
    assert_only_refused_a(room);
    assert_eq!(room.binding().await.owner.unwrap().account_id, A);
}

async fn refuse_and_assert_quarantined(room: &mut SwitchRoom, code: i32, message: &str) {
    room.refuse_on_a(code, message);
    room.dm(REFUSED).await;
    assert_terminal_failure(room, message).await;
    let a = room.account(A).await;
    assert_eq!(a.state, "quarantined");
    assert!(a.reason.as_deref().unwrap().contains(message), "{a:?}");
    assert!(room.account(B).await.rank.is_some());
}

#[tokio::test]
async fn rooms_waits_for_new_input_when_acp_quota_has_no_alternate() {
    let mut room = SwitchRoom::boot(VIBE, false).await;
    room.dm(HISTORY).await;
    assert_completed(&room.settled().await, A_ANSWER);
    room.dm(REFUSED).await;
    assert_terminal_failure(&mut room, VIBE.quota_message).await;
    assert_eq!(room.account(A).await.state, "spent");
    room.quiet().await;

    upsert_account(&room.host, B, VIBE.id).await;
    room.quiet().await;
    assert_eq!(room.launches(), [A]);
    assert_eq!(room.switches.count(), 0);
    assert_eq!(prompts(&room.wire()).len(), 2);

    room.dm(NEXT).await;
    let mut result = room.settled().await;
    if result["continuation_committed"] == true {
        assert_eq!(result["outcome"], "failed", "{result}");
        result = room.settled().await;
    }
    assert_completed(&result, B_ANSWER);
    assert_late_alternate_prompt(&room.wire());
    assert_eq!(room.launches(), [A, B]);
    room.finish().await;
}

fn assert_late_alternate_prompt(frames: &[Value]) {
    let [old, refused, next] = prompts(frames)[..] else {
        panic!("expected two A prompts and one B prompt: {frames:?}");
    };
    assert_eq!(old["account"], A);
    assert_eq!(refused["account"], A);
    assert_eq!(refused["params"]["sessionId"], A_HANDLE);
    let (history, current) = handoff_parts(next);
    assert!(
        history.contains(HISTORY) && history.contains(A_ANSWER),
        "{history}"
    );
    assert_eq!(history.matches(HANDOFF).count(), 1, "{history}");
    assert_eq!(history.matches(REFUSED).count(), 1, "{history}");
    assert!(!history.contains(NEXT), "{history}");
    assert_eq!(current.matches(NEXT).count(), 1, "{current}");
    assert!(!current.contains(REFUSED), "{current}");
    assert_fresh_b(frames);
}

#[tokio::test]
async fn raw_loop_clear_does_not_authorize_a_new_native_account_but_rooms_clear_does() {
    let mut room = SwitchRoom::boot(AGY, true).await;
    room.dm(HISTORY).await;
    assert_completed(&room.settled().await, A_ANSWER);
    let owner = room.binding().await.owner.unwrap();
    assert_eq!(owner.account_id, A);
    assert_eq!(owner.native_session_id, A_HANDLE);

    clear_loop_only(&room).await;
    assert_eq!(room.binding().await.owner.as_ref(), Some(&owner));
    let before = room.wire();
    assert_raw_b_refused(&room).await;
    assert_eq!(room.wire(), before);
    assert_eq!(room.launches(), [A]);
    assert_eq!(room.binding().await.owner.as_ref(), Some(&owner));

    let clear = call(
        &room.host.kernel,
        ROOMS,
        "clear_context",
        json!({"session_id": room.sid}),
    )
    .await;
    assert!(
        clear["error"].is_null() && clear["banner"].is_string(),
        "{clear}"
    );
    assert!(room.binding().await.owner.is_none());
    room.pin(B).await;
    room.dm(AFTER_CLEAR).await;
    assert_completed(&room.settled().await, B_ANSWER);
    let frames = room.wire();
    let [_, next] = prompts(&frames)[..] else {
        panic!("expected one A prompt and one B prompt: {frames:?}");
    };
    let current = prompt_text(next);
    assert!(current.contains(AFTER_CLEAR), "{current}");
    for cleared in [HISTORY, A_ANSWER, NEXT, HANDOFF] {
        assert!(!current.contains(cleared), "{current}");
    }
    assert_fresh_b(&frames);
    assert_eq!(room.launches(), [A, B]);
    room.finish().await;
}

async fn clear_loop_only(room: &SwitchRoom) {
    let kernel = &room.host.kernel;
    let clear = call(
        kernel,
        services::LOOP,
        "clear",
        json!({"session_id": room.sid}),
    )
    .await;
    assert_eq!(clear["session_id"], room.sid);
    let stored = call(
        kernel,
        services::SESSION,
        "get_checkpoint",
        json!({"session_id": room.sid}),
    )
    .await;
    let checkpoint: LoopCheckpoint = serde_json::from_value(stored["checkpoint"].clone()).unwrap();
    assert_eq!(checkpoint.phase, LoopPhase::Idle);
    assert!(checkpoint.messages.is_empty());
}

async fn assert_raw_b_refused(room: &SwitchRoom) {
    let raw = tokio::time::timeout(Duration::from_secs(15), call(&room.host.kernel, services::LOOP, "run_turn", json!({
        "session_id": room.sid, "prompt": NEXT,
        "model_config": {"provider": room.vendor.id, "model": room.vendor.model, "account_id": B}
    }))).await.unwrap();
    let raw: TurnRes = serde_json::from_value(raw).unwrap();
    assert!(matches!(&raw.phase, LoopPhase::Failed { .. }), "{raw:?}");
}

async fn assert_terminal_failure(room: &mut SwitchRoom, message: &str) {
    let failed = room.settled().await;
    assert_failure(&failed, message);
    assert_ne!(failed["continuation_committed"], true, "{failed}");
}

async fn prefer_b(room: &SwitchRoom) {
    accounts_write(
        &room.host.kernel,
        ACCOUNT_SET_PREFERRED,
        json!({"account_id": B, "preferred": true}),
    )
    .await;
}

fn assert_only_refused_a(room: &SwitchRoom) {
    assert_eq!(room.launches(), [A]);
    assert_eq!(room.switches.count(), 0);
    let frames = room.wire();
    let [a] = prompts(&frames)[..] else {
        panic!("expected only the refused A prompt: {frames:?}");
    };
    assert_eq!(a["account"], A);
    assert_eq!(a["params"]["sessionId"], A_HANDLE);
    assert_eq!(prompt_text(a).matches(REFUSED).count(), 1);
}
