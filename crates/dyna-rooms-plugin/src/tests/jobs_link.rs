use super::*;

struct Rig {
    state: RoomsState,
    host: FakeHost,
    room_id: String,
    root: dyna_room::api::SessionRecord,
    lead: StartSessionRes,
    worker: StartSessionRes,
}

async fn rig() -> Rig {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = created.room.id.clone();
    let root_id = created.root_session.id.clone();
    let lead = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let worker = start_child(&state, &host, &room_id, "worker", &lead.session.id).await;
    set_active_turn(&state, &host, &room_id, &worker.session.id, "turn_1").await;
    Rig {
        state,
        host,
        room_id,
        root: created.root_session,
        lead,
        worker,
    }
}

async fn call_link(
    rig: &Rig,
    method: &str,
    session_id: &str,
    payload: Value,
) -> Result<Value, HostError> {
    link_call(
        &rig.state,
        &rig.host,
        method,
        json!({
            "room_id": &rig.room_id,
            "session_id": session_id,
            "payload": payload,
        }),
    )
    .await
}

#[tokio::test]
async fn link_interrupt_reports_none_owner_parent_and_above() {
    let rig = rig().await;
    let sid = rig.worker.session.id.clone();
    let none = call_link(&rig, "link_interrupt", &sid, json!({}))
        .await
        .unwrap();
    assert_eq!(none["from"], Value::Null);

    let post_parent = json!({ "text": "check in", "mentions": ["@worker"] });
    assert!(
        tool_call(
            &rig.state,
            &rig.host,
            &rig.lead.session.id,
            "post",
            post_parent
        )
        .await
        .ok
    );
    let from_parent = call_link(&rig, "link_interrupt", &sid, json!({}))
        .await
        .unwrap();
    assert_eq!(
        from_parent["from"],
        json!({ "kind": "parent", "name": "lead" })
    );

    let payload = pre_model_payload(sid.clone(), 1, 1, Vec::new());
    pre_model::on_pre_model_local(&rig.state, &rig.host, payload)
        .await
        .unwrap();

    let post_root = json!({ "text": "stop", "mentions": ["@worker"] });
    assert!(
        tool_call(&rig.state, &rig.host, &rig.root.id, "post", post_root)
            .await
            .ok
    );
    let from_above = call_link(&rig, "link_interrupt", &sid, json!({}))
        .await
        .unwrap();
    assert_eq!(
        from_above["from"],
        json!({ "kind": "above", "name": rig.root.name })
    );

    let payload = pre_model_payload(sid.clone(), 1, 2, Vec::new());
    pre_model::on_pre_model_local(&rig.state, &rig.host, payload)
        .await
        .unwrap();

    let dm = json!({ "room_id": &rig.room_id, "session_id": &sid, "text": "ping" });
    owner_call(&rig.state, &rig.host, "owner_dm", dm)
        .await
        .unwrap();
    let from_owner = call_link(&rig, "link_interrupt", &sid, json!({}))
        .await
        .unwrap();
    assert_eq!(
        from_owner["from"],
        json!({ "kind": "owner", "name": "owner" })
    );
}

#[tokio::test]
async fn link_wake_is_idempotent_per_job_and_wakes_for_new_jobs() {
    let rig = rig().await;
    let sid = rig.worker.session.id.clone();
    let before = store::read_feed(&rig.host, &rig.room_id, 0, None)
        .await
        .unwrap()
        .len();

    let first = call_link(
        &rig,
        "link_wake",
        &sid,
        json!({ "job_id": "j1", "text": "job j1 ended" }),
    )
    .await
    .unwrap();
    assert_eq!(first, json!({ "woken": true, "duplicate": false }));

    let second = call_link(
        &rig,
        "link_wake",
        &sid,
        json!({ "job_id": "j1", "text": "job j1 ended" }),
    )
    .await
    .unwrap();
    assert_eq!(second, json!({ "woken": false, "duplicate": true }));

    let after_dup = store::read_feed(&rig.host, &rig.room_id, 0, None)
        .await
        .unwrap();
    assert_eq!(after_dup.len(), before + 1);
    assert_eq!(after_dup.last().unwrap().from, Principal::Engine);
    assert_eq!(after_dup.last().unwrap().post.text, "job j1 ended");

    let other = call_link(
        &rig,
        "link_wake",
        &sid,
        json!({ "job_id": "j2", "text": "job j2 ended" }),
    )
    .await
    .unwrap();
    assert_eq!(other, json!({ "woken": true, "duplicate": false }));

    let after_other = store::read_feed(&rig.host, &rig.room_id, 0, None)
        .await
        .unwrap();
    assert_eq!(after_other.len(), before + 2);
}

#[tokio::test]
async fn link_wake_rejects_empty_job_id_or_text() {
    let rig = rig().await;
    let sid = rig.worker.session.id.clone();
    let err = call_link(
        &rig,
        "link_wake",
        &sid,
        json!({ "job_id": "  ", "text": "done" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "invalid_input");

    let err = call_link(
        &rig,
        "link_wake",
        &sid,
        json!({ "job_id": "j1", "text": "   " }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "invalid_input");
}

#[tokio::test]
async fn customize_box_ships_link_client_then_jobs_plugin() {
    let rig = rig().await;
    let out = owner_call(
        &rig.state,
        &rig.host,
        "customize_box",
        json!({ "session_id": &rig.worker.session.id }),
    )
    .await
    .unwrap();
    let plugins = out["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 2);
    assert_eq!(plugins[0]["host_path"], "dyna_link_client.wasm");
    assert_eq!(plugins[0]["configure_service"], "service.dyna_link_client");
    assert_eq!(plugins[1], json!({ "host_path": "dyna_jobs_plugin.wasm" }));
}
