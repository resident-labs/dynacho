use super::*;

use crate::models::FeedEntry;
use crate::ops::ListRoomsRes;

const UI_SERVICES: [&str; 2] = ["service.dyna_ui", "service.dyna_rooms_ui"];

#[derive(Default)]
struct NoUiHost {
    inner: FakeHost,
    ui_calls: Mutex<Vec<String>>,
}

impl Host for NoUiHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if UI_SERVICES.contains(&service) {
            self.ui_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("{service}.{method}"));
            return Box::pin(async move {
                Err(HostError::new("forbidden", format!("{service}.{method}")))
            });
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit_intercept(topic, data)
    }

    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }

    fn spawn_wake(&self, room_id: String, session_id: String) {
        self.inner.spawn_wake(room_id, session_id);
    }
}

async fn call<H: Host>(state: &RoomsState, host: &H, method: &str, input: Value) -> Value {
    let meta = CallMeta {
        service: SERVICE,
        method,
    };
    api::dispatch(state, host, meta, input)
        .await
        .unwrap_or_else(|err| panic!("{method}: {}: {}", err.code, err.message))
}

async fn room_with_child<H: Host>(state: &RoomsState, host: &H) -> (String, String) {
    let created: CreateRoomRes =
        decode(call(state, host, "create_room", json!({"name": "dyna", "root_profile": "test"})).await).unwrap();
    let room_id = created.room.id;
    let child: StartSessionRes = decode(
        call(
            state,
            host,
            "owner_start_session",
            json!({"room_id": room_id, "name": "lead", "parent": created.root_session.id, "profile": "test"}),
        )
        .await,
    )
    .unwrap();
    (room_id, child.session.id)
}

async fn feed<H: Host>(state: &RoomsState, host: &H, room_id: &str) -> Vec<FeedEntry> {
    decode(call(state, host, "read_feed", json!({"room_id": room_id})).await).unwrap()
}

async fn feed_head<H: Host>(state: &RoomsState, host: &H, room_id: &str) -> u64 {
    let res: ListRoomsRes = decode(call(state, host, "list_rooms", Value::Null).await).unwrap();
    res.rooms
        .into_iter()
        .find(|r| r.id == room_id)
        .and_then(|r| r.feed_head)
        .unwrap_or(0)
}

#[tokio::test]
async fn the_owner_methods_the_screens_use_never_call_a_ui_service() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = NoUiHost::default();
    let (room_id, session_id) = room_with_child(&state, &host).await;
    let _ = call(&state, &host, "list_rooms", Value::Null).await;
    let _ = call(&state, &host, "list_sessions", json!({"room_id": room_id})).await;
    let _ = feed(&state, &host, &room_id).await;
    let _ = call(
        &state,
        &host,
        "read_feed_tail",
        json!({"room_id": room_id, "limit": 100, "feed_only": true}),
    )
    .await;
    let _ = call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "hello"})).await;
    let _ = call(
        &state,
        &host,
        "owner_dm",
        json!({"room_id": room_id, "session_id": session_id, "text": "hi"}),
    )
    .await;
    let pending = json!({"room_id": room_id, "session_id": session_id});
    let _ = call(&state, &host, "owner_pending", pending).await;
    let _ = call(&state, &host, "owner_set_paused", json!({"room_id": room_id, "paused": true})).await;
    let _ = call(&state, &host, "owner_set_paused", json!({"room_id": room_id, "paused": false})).await;
    let _ = call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": session_id}),
    )
    .await;
    let calls = host.ui_calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(calls.is_empty(), "rooms called a UI service: {calls:?}");
}

#[tokio::test]
async fn owner_dm_posts_to_the_session_dm_and_refuses_a_closed_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, session_id) = room_with_child(&state, &host).await;
    let posted: PostRes = decode(
        call(
            &state,
            &host,
            "owner_dm",
            json!({"room_id": room_id, "session_id": session_id, "text": "hi"}),
        )
        .await,
    )
    .unwrap();
    let entry = feed(&state, &host, &room_id)
        .await
        .into_iter()
        .find(|e| e.seq == posted.seq)
        .unwrap();
    assert_eq!(entry.surface, Surface::Dm);
    assert_eq!(entry.from, Principal::Owner);
    assert_eq!(entry.post.text, "hi");
    assert_eq!(posted.delivered_to, vec![session_id.clone()]);

    let _ = call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": session_id}),
    )
    .await;
    let meta = CallMeta {
        service: SERVICE,
        method: "owner_dm",
    };
    let refused = api::dispatch(
        &state,
        &host,
        meta,
        json!({"room_id": room_id, "session_id": session_id, "text": "late"}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "no_session");
}

#[tokio::test]
async fn feed_head_is_the_last_feed_seq_and_moves_with_each_post() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, _) = room_with_child(&state, &host).await;
    let last = feed(&state, &host, &room_id).await.last().map_or(0, |e| e.seq);
    assert_eq!(feed_head(&state, &host, &room_id).await, last);
    let posted: PostRes = decode(
        call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "one"})).await,
    )
    .unwrap();
    assert_eq!(feed_head(&state, &host, &room_id).await, posted.seq);
    assert!(posted.seq > last);
}

#[tokio::test]
async fn owner_dm_refuses_blank_text() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let (room_id, session_id) = room_with_child(&state, &host).await;
    let meta = CallMeta {
        service: SERVICE,
        method: "owner_dm",
    };
    let refused = api::dispatch(
        &state,
        &host,
        meta,
        json!({"room_id": room_id, "session_id": session_id, "text": "  "}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "invalid_input");
}
