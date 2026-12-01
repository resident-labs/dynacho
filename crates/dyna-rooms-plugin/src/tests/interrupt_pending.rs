use super::*;

struct Rig {
    state: RoomsState,
    host: FakeHost,
    room_id: String,
    root: dyna_room::api::SessionRecord,
    lead: StartSessionRes,
    worker: StartSessionRes,
    sib: StartSessionRes,
}

async fn rig() -> Rig {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let root_id = created.root_session.id.clone();
    let lead = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let worker = start_child(&state, &host, &room_id, "worker", &lead.session.id).await;
    let sib = start_child(&state, &host, &room_id, "sib", &lead.session.id).await;
    set_active_turn(&state, &host, &room_id, &worker.session.id, "turn_1").await;
    let root = created.root_session;
    Rig {
        state,
        host,
        room_id,
        root,
        lead,
        worker,
        sib,
    }
}

async fn interrupt(rig: &Rig, session_id: &str) -> Value {
    let input = json!({ "session_id": session_id });
    let out = owner_call(&rig.state, &rig.host, "interrupt_pending", input)
        .await
        .unwrap();
    out["from"].clone()
}

async fn post_as(rig: &Rig, from: &str, to: &str) {
    let args = json!({ "text": "ping", "mentions": [format!("@{to}")] });
    let res = tool_call(&rig.state, &rig.host, from, "post", args).await;
    assert!(res.ok, "{}", res.output);
}

#[tokio::test]
async fn nothing_pending_is_none() {
    let rig = rig().await;
    assert_eq!(interrupt(&rig, &rig.worker.session.id).await, Value::Null);
}

#[tokio::test]
async fn an_owner_dm_is_the_owner() {
    let rig = rig().await;
    let sid = &rig.worker.session.id;
    let dm = json!({ "room_id": &rig.room_id, "session_id": sid, "text": "look" });
    owner_call(&rig.state, &rig.host, "owner_dm", dm)
        .await
        .unwrap();
    assert_eq!(
        interrupt(&rig, sid).await,
        json!({ "kind": "owner", "name": "owner" })
    );
}

#[tokio::test]
async fn the_parent_is_named_as_the_parent() {
    let rig = rig().await;
    let sid = rig.worker.session.id.clone();
    post_as(&rig, &rig.lead.session.id, "worker").await;
    assert_eq!(
        interrupt(&rig, &sid).await,
        json!({ "kind": "parent", "name": "lead" })
    );
    post_as(&rig, &rig.root.id, "lead").await;
    assert_eq!(
        interrupt(&rig, &rig.lead.session.id).await,
        json!({ "kind": "parent", "name": rig.root.name })
    );
}

#[tokio::test]
async fn a_grandparent_alone_is_above() {
    let rig = rig().await;
    let sid = rig.worker.session.id.clone();
    post_as(&rig, &rig.root.id, "worker").await;
    assert_eq!(
        interrupt(&rig, &sid).await,
        json!({ "kind": "above", "name": rig.root.name })
    );
}

#[tokio::test]
async fn a_sibling_a_child_and_a_notice_do_not_interrupt() {
    let rig = rig().await;
    let sid = rig.worker.session.id.clone();
    post_as(&rig, &rig.sib.session.id, "worker").await;
    let notice = json!({ "room_id": &rig.room_id, "target_session_id": &sid, "text": "job done" });
    owner_call(&rig.state, &rig.host, "post_notice", notice)
        .await
        .unwrap();
    assert_eq!(interrupt(&rig, &sid).await, Value::Null);
    set_active_turn(
        &rig.state,
        &rig.host,
        &rig.room_id,
        &rig.lead.session.id,
        "turn_2",
    )
    .await;
    post_as(&rig, &sid, "lead").await;
    assert_eq!(interrupt(&rig, &rig.lead.session.id).await, Value::Null);
}

#[tokio::test]
async fn a_taken_message_stops_interrupting() {
    let rig = rig().await;
    let sid = rig.worker.session.id.clone();
    let dm = json!({ "room_id": &rig.room_id, "session_id": &sid, "text": "look" });
    owner_call(&rig.state, &rig.host, "owner_dm", dm)
        .await
        .unwrap();
    assert_ne!(interrupt(&rig, &sid).await, Value::Null);
    let payload = pre_model_payload(sid.clone(), 1, 1, Vec::new());
    pre_model::on_pre_model_local(&rig.state, &rig.host, payload)
        .await
        .unwrap();
    assert_eq!(interrupt(&rig, &sid).await, Value::Null);
}
