use super::*;
use crate::claim::{ClaimedWake, claim_turn};
use crate::turn_handoff::WakeAction;
use dyna_room::settle::NoticeKind;
use dyna_room::types::ReplyChannel;

const DM: &str = "Your final response goes to the owner in your DM.";
const MIXED_FEED: &str = "A nonblank final response can go to multiple destinations, including the room feed. Keep private details out of it.";
const POSTED_DM: &str = "You have already posted to this destination. You may leave the final response blank; any nonblank final response goes to the owner in your DM.";
const NONE: &str = "This input has no automatic reply.";

struct Rig {
    state: RoomsState,
    host: FakeHost,
    room: String,
    sid: String,
}

impl Rig {
    async fn new() -> Self {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let created = setup_room(&state, &host).await;
        Self {
            state,
            host,
            room: created.room.id,
            sid: created.root_session.id,
        }
    }

    fn ids(&self) -> (&str, &str) {
        (&self.room, &self.sid)
    }

    async fn dm(&self) {
        owner_dm(&self.state, &self.host, self.ids(), "private question").await;
    }

    async fn claim_prompt(&self) -> (String, String) {
        let action = claim_turn(&self.state, &self.host, &self.room, &self.sid)
            .await
            .unwrap();
        let Some(ClaimedWake::Run(WakeAction::Start {
            turn_id, prompt, ..
        })) = action
        else {
            panic!("expected a fresh turn");
        };
        (turn_id, prompt)
    }

    async fn claim(&self) -> String {
        self.claim_prompt().await.0
    }

    async fn notice(&self, id: &str) {
        job_notice(
            &self.state,
            &self.host,
            &self.sid,
            id,
            JobCompletionStatus::Cancelled,
        )
        .await;
    }

    async fn injected_frame(&self) -> String {
        self.notice("a").await;
        let payload = pre_model_payload(self.sid.clone(), 7, 2, Vec::new());
        let out = pre_model::on_pre_model_local(&self.state, &self.host, payload)
            .await
            .unwrap();
        let msg = out
            .messages
            .iter()
            .find(|m| m.visible && m.content.ends_with("\n\njob a cancelled"))
            .unwrap();
        let rt = load_session(&self.state, &self.host, &self.room, &self.sid)
            .await
            .unwrap();
        let delivery = rt
            .value
            .open_deliveries
            .iter()
            .find(|d| d.surface == Surface::Engine && d.steered)
            .unwrap();
        assert_eq!(delivery.state, DeliveryState::Taken);
        assert_eq!(delivery.reply, ReplyChannel::none());
        msg.content.clone()
    }

    async fn settle(&self, turn: &str, text: &str) {
        settle(&self.state, &self.host, self.ids(), turn, text).await;
    }

    async fn assert_private_answer(&self, text: &str) {
        let replies = session_replies(&self.host, self.ids()).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].post.text, text);
        assert_eq!(
            replies[0].post.home,
            Conversation::Dm {
                session: self.sid.clone()
            }
        );
        assert_eq!(replies[0].post.mentions, [Principal::Owner]);
        assert!(!replies[0].is_room_feed());
        assert!(replies[0].deliveries.is_empty());
    }
}

#[tokio::test]
async fn notice_preserves_the_active_private_reply_not_a_carried_debt() {
    let rig = Rig::new().await;
    rig.dm().await;
    let turn = rig.claim().await;
    assert!(
        load_session(&rig.state, &rig.host, &rig.room, &rig.sid)
            .await
            .unwrap()
            .value
            .replies_owed
            .is_empty()
    );
    let frame = rig.injected_frame().await;
    assert!(frame.contains(DM), "{frame}");
    rig.settle(&turn, "private answer").await;
    rig.assert_private_answer("private answer").await;
}

#[tokio::test]
async fn notice_preserves_a_private_reply_carried_from_a_waiting_turn() {
    let rig = Rig::new().await;
    rig.dm().await;
    let turn = rig.claim().await;
    register_wait(&rig.state, &rig.host, &rig.sid, "a").await;
    rig.settle(&turn, "intermediate answer").await;
    assert!(session_replies(&rig.host, rig.ids()).await.is_empty());
    rig.notice("b").await;
    let next = rig.claim().await;
    assert!(rig.injected_frame().await.contains(DM));
    rig.settle(&next, "private final").await;
    rig.assert_private_answer("private final").await;
}

#[tokio::test]
async fn matching_post_allows_blank_but_nonblank_still_reaches_the_private_destination() {
    for final_text in ["", "final detail"] {
        let rig = Rig::new().await;
        rig.dm().await;
        let turn = rig.claim().await;
        let post = PostInput {
            room_id: rig.room.clone(),
            from: Principal::session(&rig.sid),
            surface: Surface::Dm,
            req: decode(json!({"text":"progress"})).unwrap(),
            attachments: Vec::new(),
        };
        ops::post_message(&rig.state, &rig.host, post)
            .await
            .unwrap();
        let frame = rig.injected_frame().await;
        assert!(frame.contains(POSTED_DM), "{frame}");
        rig.settle(&turn, final_text).await;
        let feed = store::read_feed(&rig.host, &rig.room, 0, None)
            .await
            .unwrap();
        assert!(
            !feed
                .iter()
                .any(|e| e.notice_kind == Some(NoticeKind::BlankFinalReply))
        );
        let replies = session_replies(&rig.host, rig.ids()).await;
        assert_eq!(replies.len(), if final_text.is_empty() { 1 } else { 2 });
        assert_eq!(replies[0].post.text, "progress");
        if !final_text.is_empty() {
            assert_eq!(replies[1].post.text, final_text);
            assert_eq!(replies[1].post.mentions, [Principal::Owner]);
        }
        assert!(replies.iter().all(|e| e.post.home
            == (Conversation::Dm {
                session: rig.sid.clone()
            })));
    }
}

#[tokio::test]
async fn an_explicit_end_post_still_silences_a_later_final() {
    let rig = Rig::new().await;
    rig.dm().await;
    let turn = rig.claim().await;
    let post = PostInput {
        room_id: rig.room.clone(),
        from: Principal::session(&rig.sid),
        surface: Surface::Dm,
        req: decode(json!({"text":"finished", "end_turn":true})).unwrap(),
        attachments: Vec::new(),
    };
    ops::post_message(&rig.state, &rig.host, post)
        .await
        .unwrap();
    assert!(rig.injected_frame().await.contains(NONE));
    rig.settle(&turn, "not routed").await;
    let replies = session_replies(&rig.host, rig.ids()).await;
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].post.text, "finished");
}

#[tokio::test]
async fn notice_after_a_completed_private_turn_does_not_create_a_reply() {
    let rig = Rig::new().await;
    rig.dm().await;
    let turn = rig.claim().await;
    rig.settle(&turn, "first answer").await;
    rig.notice("b").await;
    let next = rig.claim().await;
    assert!(rig.injected_frame().await.contains(NONE));
    rig.settle(&next, "unrouted text").await;
    rig.assert_private_answer("first answer").await;
}

#[tokio::test]
async fn notice_does_not_promise_privacy_for_a_mixed_destination_batch() {
    let rig = Rig::new().await;
    rig.dm().await;
    let turn = rig.claim().await;
    owner_call(
        &rig.state,
        &rig.host,
        "owner_post",
        json!({"room_id":rig.room,"text":"public question"}),
    )
    .await
    .unwrap();
    let frame = rig.injected_frame().await;
    assert!(frame.contains(MIXED_FEED), "{frame}");
    rig.settle(&turn, "shared answer").await;
    let replies = session_replies(&rig.host, rig.ids()).await;
    assert_eq!(replies.len(), 2);
    assert!(replies.iter().any(|e| e.is_room_feed()));
    assert!(replies.iter().any(|e| e.post.home
        == (Conversation::Dm {
            session: rig.sid.clone()
        })));
}

#[tokio::test]
async fn a_notice_only_turn_warns_of_both_carried_destinations() {
    let rig = Rig::new().await;
    rig.dm().await;
    owner_call(
        &rig.state,
        &rig.host,
        "owner_post",
        json!({"room_id":rig.room,"text":"public question"}),
    )
    .await
    .unwrap();
    let turn = rig.claim().await;
    register_wait(&rig.state, &rig.host, &rig.sid, "a").await;
    rig.settle(&turn, "intermediate private text").await;
    assert!(session_replies(&rig.host, rig.ids()).await.is_empty());
    rig.notice("a").await;
    let (next, prompt) = rig.claim_prompt().await;
    assert_eq!(
        prompt,
        format!("[Dyna] From the Dyna engine, as a system notice. {MIXED_FEED}\n\njob a cancelled")
    );
    rig.settle(&next, "shared result").await;
    let replies = session_replies(&rig.host, rig.ids()).await;
    assert_eq!(replies.len(), 2);
    assert!(
        replies
            .iter()
            .all(|e| e.post.text == "shared result" && e.post.mentions == [Principal::Owner])
    );
    assert!(replies.iter().any(|e| e.is_room_feed()));
    assert!(replies.iter().any(|e| e.post.home
        == (Conversation::Dm {
            session: rig.sid.clone()
        })));
}
