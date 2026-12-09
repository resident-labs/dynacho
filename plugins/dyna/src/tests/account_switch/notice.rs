use dyna_room::types::{Principal, Surface};

use super::*;

async fn switched_notices(host: &FakeHost, room: &str) -> Vec<crate::models::FeedEntry> {
    store::read_feed(host, room, 0, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.post.text.ends_with("switched accounts."))
        .collect()
}

async fn first_turn_on_a(state: &RoomsState, host: &FakeHost, room: &str, sid: &str) {
    *host.profile_runtimes.lock().unwrap() = [("test".into(), "cli".into())].into();
    *host.account_providers.lock().unwrap() = serde_json::from_value(json!([
        {"id":"mock","name":"Mock","icon":"","service":ACP,"runtime_id":"cli"}
    ]))
    .unwrap();
    complete_on(host, sid, "acc-a");
    post_dm(state, host, (room, sid), "Start on account A.").await;
    wake::wake_session(state, host, room, sid).await.unwrap();
}

#[tokio::test]
async fn confirmed_account_change_posts_one_quiet_notice_without_ids() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = switch_test_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    first_turn_on_a(&state, &host, room, sid).await;
    assert!(switched_notices(&host, room).await.is_empty());

    *host.acquire_switch_from.lock().unwrap() = Some("acc-a".into());
    host.set_now_ms(host.now_ms() + 60_000);
    post_dm(&state, &host, (room, sid), "Move to account B.").await;
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert!(
        switched_notices(&host, room).await.is_empty(),
        "a requested switch is not a confirmed one"
    );

    complete_on(&host, sid, "acc-b");
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    let notices = switched_notices(&host, room).await;
    assert_eq!(notices.len(), 1);
    let notice = &notices[0];
    assert_eq!(notice.from, Principal::Engine);
    assert_eq!(notice.surface, Surface::Engine);
    assert!(notice.deliveries.is_empty() && !notice.end_turn);
    assert!(notice.post.mentions.is_empty());
    assert!(!notice.post.text.contains("acc-"));
    assert!(account_switch::source(&host, sid).await.unwrap().is_none());

    host.set_now_ms(host.now_ms() + 60_000);
    complete_on(&host, sid, "acc-b");
    post_dm(&state, &host, (room, sid), "Keep going on B.").await;
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert_eq!(switched_notices(&host, room).await.len(), 1);
}

#[tokio::test]
async fn accepted_prompt_that_ends_in_quota_refusal_posts_no_switch_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = switch_test_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    first_turn_on_a(&state, &host, room, sid).await;

    *host.acquire_switch_from.lock().unwrap() = Some("acc-a".into());
    host.set_now_ms(host.now_ms() + 60_000);
    post_dm(&state, &host, (room, sid), "Move to another account.").await;
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert!(account_switch::source(&host, sid).await.unwrap().is_some());

    complete_on(&host, sid, "acc-b");
    host.turn_results
        .lock()
        .unwrap()
        .back_mut()
        .unwrap()
        .as_mut()
        .unwrap()
        .phase = LoopPhase::Failed {
        error: "Model quota exceeded.".to_owned(),
    };
    wake::wake_session(&state, &host, room, sid).await.unwrap();

    let admitted = crate::handoff_state::read(&host, sid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.binding.account, "acc-b");
    assert!(admitted.delivery == crate::handoff_state::Delivery::Inline);
    assert!(account_switch::source(&host, sid).await.unwrap().is_none());
    assert!(switched_notices(&host, room).await.is_empty());
}

#[tokio::test]
async fn turns_without_a_confirmed_account_change_post_no_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = switch_test_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    first_turn_on_a(&state, &host, room, sid).await;
    host.set_now_ms(host.now_ms() + 60_000);
    complete_on(&host, sid, "acc-a");
    post_dm(&state, &host, (room, sid), "Same account again.").await;
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert!(switched_notices(&host, room).await.is_empty());
}

#[tokio::test]
async fn native_recovery_settlement_posts_no_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room, sid) = (&created.room.id, &created.root_session.id);
    let mut rt = load_session(&state, &host, room, sid).await.unwrap();
    rt.value.continuation = Some(account_switch::Continuation::NativeRecovery {
        provider: "old-cli".into(),
        account: "acc-a".into(),
    });
    rt.save(&host).await.unwrap();
    drop(rt);
    post_dm(&state, &host, (room, sid), "Recover.").await;
    complete_on(&host, sid, "acc-a");
    wake::wake_session(&state, &host, room, sid).await.unwrap();
    assert!(switched_notices(&host, room).await.is_empty());
}
