use dyna_session_contracts::{AcpToolAdmission, AcpToolSelection};
use serde_json::json;

use super::FakeHost;
use crate::api::RoomsState;
use crate::models::RoomsConfig;
use crate::store::{NS_INDEX, NS_SESS, put_kv, sess_key, sess_room_key};
use crate::{acp_admission, handoff_state, handoff_transition};

fn request(session_id: &str) -> AcpToolAdmission {
    AcpToolAdmission {
        session_id: session_id.into(),
        loop_turn_id: 8,
        route_provider: "cli".into(),
        route_model: "mock".into(),
        account_id: Some("account-a".into()),
        selection: AcpToolSelection::Unresolved,
    }
}

async fn seed(host: &FakeHost, sid: &str, room_turn: &str) {
    put_kv(host, NS_INDEX, &sess_room_key(sid), &"room")
        .await
        .unwrap();
    put_kv(
        host,
        NS_SESS,
        &sess_key(sid),
        &json!({
            "active_turn": { "turn_id": room_turn, "started_at_ms": 0 }
        }),
    )
    .await
    .unwrap();
}

async fn legacy_admission(host: &FakeHost, sid: &str) {
    put_kv(host, NS_SESS, &format!("last_binding/{sid}"), &json!({
        "binding": { "provider": "cli", "model": "mock", "account": "account-a", "runtime": "acp" },
        "room_turn_id": "current", "loop_turn_id": 8, "route_provider": "cli", "route_model": "mock",
        "delivery": "Pending", "had_prefix": false
    })).await.unwrap();
}

#[tokio::test]
async fn only_clean_absence_is_unmanaged() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    assert_eq!(
        acp_admission::read(&state, &host, &request("outside"))
            .await
            .unwrap(),
        AcpToolSelection::Unmanaged
    );
    legacy_admission(&host, "partial").await;
    assert!(
        acp_admission::read(&state, &host, &request("partial"))
            .await
            .is_err()
    );
    seed(&host, "waiting", "current").await;
    assert!(
        acp_admission::read(&state, &host, &request("waiting"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn legacy_selection_is_ordinary_and_must_match_the_current_turn_exactly() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    seed(&host, "one", "current").await;
    seed(&host, "two", "outside").await;
    legacy_admission(&host, "one").await;
    legacy_admission(&host, "two").await;
    let current = request("one");
    assert_eq!(
        acp_admission::read(&state, &host, &current).await.unwrap(),
        AcpToolSelection::Admitted { direct_tool: None }
    );
    for invalid in [
        request("two"),
        AcpToolAdmission {
            account_id: None,
            ..request("one")
        },
        AcpToolAdmission {
            account_id: Some("account-b".into()),
            ..request("one")
        },
        AcpToolAdmission {
            loop_turn_id: 7,
            ..request("one")
        },
        AcpToolAdmission {
            route_model: "other".into(),
            ..request("one")
        },
        AcpToolAdmission {
            route_provider: "other".into(),
            ..request("one")
        },
    ] {
        assert_eq!(
            acp_admission::read(&state, &host, &invalid)
                .await
                .unwrap_err()
                .code,
            "acp_admission_mismatch"
        );
    }
}

#[tokio::test]
async fn matching_pending_turn_cannot_use_a_local_account_fallback() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    seed(&host, "one", "current").await;
    legacy_admission(&host, "one").await;
    let mut admitted = handoff_state::read(&host, "one").await.unwrap().unwrap();
    for (saved, requested) in [
        ("", Some("")),
        (" ", Some(" ")),
        ("default", None),
        ("default", Some("default ")),
        (" account-a", Some(" account-a")),
    ] {
        admitted.binding.account = saved.into();
        handoff_state::save(&host, "one", &admitted).await.unwrap();
        let req = AcpToolAdmission {
            account_id: requested.map(str::to_owned),
            ..request("one")
        };
        assert_eq!(
            acp_admission::read(&state, &host, &req)
                .await
                .unwrap_err()
                .code,
            "acp_admission_mismatch"
        );
    }
}

#[tokio::test]
async fn narrow_admission_reopens_a_verified_legacy_owner_even_without_a_previous_row() {
    let host = FakeHost::default();
    legacy_admission(&host, "one").await;
    let mut previous = handoff_state::read(&host, "one").await.unwrap().unwrap();
    previous.delivery = handoff_state::Delivery::Inline;
    let native = serde_json::from_value(json!({
        "owner": { "provider_id": "cli", "account_id": "account-a", "native_session_id": "legacy" },
        "in_flight": false, "unusable": false
    }))
    .unwrap();
    for prior in [None, Some(&previous)] {
        assert!(
            handoff_transition::fresh_reason(prior, None, &native, &previous.binding, None)
                .is_none()
        );
        assert_eq!(
            handoff_transition::fresh_reason(
                prior,
                None,
                &native,
                &previous.binding,
                Some("code_exec")
            ),
            Some("The CLI tool selection changed.")
        );
    }
    previous.acp_direct_tool = Some("code_exec".into());
    assert!(
        handoff_transition::fresh_reason(Some(&previous), None, &native, &previous.binding, None)
            .is_some()
    );
    assert!(
        handoff_transition::fresh_reason(
            Some(&previous),
            None,
            &native,
            &previous.binding,
            Some("code_exec")
        )
        .is_none()
    );
}

#[tokio::test]
async fn select_refuses_requested_narrow_mode_without_declared_bridge_and_keeps_ordinary() {
    let host = FakeHost::default();
    assert_eq!(
        acp_admission::select(&host, "ses_ord", false)
            .await
            .unwrap(),
        None
    );
    let err = acp_admission::select(&host, "ses_narrow", true)
        .await
        .unwrap_err();
    assert_eq!(err.code, "narrow_acp_unavailable");
}
