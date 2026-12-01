use dyna_room::settle::NoticeKind;
use nacho_contracts::agent::{LoopPhase, TurnRes};

use super::*;
use crate::ops::PostNoticeReq;

async fn post_notice(
    state: &RoomsState,
    host: &FakeHost,
    ids: (&str, &str),
    text: &str,
    notice_kind: NoticeKind,
) -> u64 {
    let (room_id, target_id) = ids;
    ops::post_notice(
        state,
        host,
        PostNoticeReq {
            room_id: room_id.to_owned(),
            target_session_id: Some(target_id.to_owned()),
            text: text.to_owned(),
            notice_kind: Some(notice_kind),
            client_id: None,
            immediate: false,
            attachments: Vec::new(),
        },
    )
    .await
    .unwrap()
    .seq
}

fn disk_low(host: &str) -> NoticeKind {
    NoticeKind::HostDiskLow {
        host: host.to_owned(),
    }
}

fn queue_ack(host: &FakeHost, session_id: &str) {
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: session_id.to_owned(),
            turn_id: 1,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "ack".to_owned(),
            },
            steps_executed: 1,
        }));
}

#[tokio::test]
async fn superseded_restart_and_disk_notices_marked_read_before_turn_claim() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let ids = (created.room.id.as_str(), created.root_session.id.as_str());

    let r1 = post_notice(
        &state,
        &host,
        ids,
        "restart old",
        NoticeKind::EngineRestarted,
    )
    .await;
    let r2 = post_notice(
        &state,
        &host,
        ids,
        "restart new",
        NoticeKind::EngineRestarted,
    )
    .await;
    let d1_old = post_notice(&state, &host, ids, "disk h1 old", disk_low("h1")).await;
    let d1_new = post_notice(&state, &host, ids, "disk h1 new", disk_low("h1")).await;
    let d2 = post_notice(&state, &host, ids, "disk h2 only", disk_low("h2")).await;

    queue_ack(&host, ids.1);
    wake::wake_session(&state, &host, ids.0, ids.1)
        .await
        .unwrap();

    let prompt = host.turn_reqs.lock().unwrap()[0].prompt.clone();
    assert!(prompt.contains("restart new"));
    assert!(prompt.contains("disk h1 new"));
    assert!(prompt.contains("disk h2 only"));
    assert!(!prompt.contains("restart old"));
    assert!(!prompt.contains("disk h1 old"));

    let rt = load_session(&state, &host, ids.0, ids.1)
        .await
        .unwrap()
        .value;
    let by_seq = |seq: u64| rt.open_deliveries.iter().find(|d| d.seq == seq).unwrap();
    for superseded in [r1, d1_old] {
        let d = by_seq(superseded);
        assert_eq!(d.state, DeliveryState::Read);
        assert!(d.turn.is_none());
    }
    for kept in [r2, d1_new, d2] {
        let d = by_seq(kept);
        assert_eq!(d.state, DeliveryState::Read);
        assert!(d.turn.is_some());
    }
}
