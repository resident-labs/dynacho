use dyna_session_contracts::{
    DeliverRes, InterruptPendingRes, ListNodesRes, METHOD_DELIVER, METHOD_GET_NODE,
    METHOD_INTERRUPT_PENDING, METHOD_LINK_DELIVER, METHOD_LINK_INTERRUPT, METHOD_LIST_NODES,
    SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use serde_json::{Value, json};

use crate::api::{self, CallMeta, RoomsState};
use crate::host::{HostError, decode};
use crate::models::RoomsConfig;
use crate::store;
use crate::tests::{FakeHost, owner_call, setup_room, start_child};

async fn inbox_call(
    state: &RoomsState,
    host: &FakeHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    api::dispatch(
        state,
        host,
        CallMeta {
            service: SESSION_INBOX,
            method,
        },
        input,
    )
    .await
}

async fn tree_call(
    state: &RoomsState,
    host: &FakeHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    api::dispatch(
        state,
        host,
        CallMeta {
            service: SESSION_TREE,
            method,
        },
        input,
    )
    .await
}

#[tokio::test]
async fn rooms_session_inbox_delivers_and_dedupes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let req = json!({
        "session_id": lead.session.id,
        "text": "job done",
        "kind": "job",
        "wake": true,
        "dedupe_key": "j1"
    });

    let first: DeliverRes =
        decode(inbox_call(&state, &host, METHOD_DELIVER, req.clone()).await.unwrap()).unwrap();
    assert_eq!(first, DeliverRes { delivered: true, woke: true });

    let dup: DeliverRes =
        decode(inbox_call(&state, &host, METHOD_DELIVER, req).await.unwrap()).unwrap();
    assert_eq!(dup, DeliverRes { delivered: false, woke: false });

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(feed.iter().filter(|e| e.post.text == "job done").count(), 1);
}

#[tokio::test]
async fn rooms_session_inbox_notify_only_stays_visible_without_starting_a_turn() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (&created.room.id, &created.root_session.id);
    let text = "stalled responsibility escalated to the owner";
    let res: DeliverRes = decode(
        inbox_call(
            &state,
            &host,
            METHOD_DELIVER,
            json!({ "session_id": root_id, "text": text, "kind": "checkin", "wake": false }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res, DeliverRes { delivered: true, woke: false });

    let live_wakes = std::mem::take(&mut *host.wakes.lock().unwrap());
    let restarted = RoomsState::new(RoomsConfig::default());
    crate::wake::reconcile_startup(&restarted, &host).await.unwrap();
    let startup_wakes = std::mem::take(&mut *host.wakes.lock().unwrap());
    // Drive the executor even if no wake was queued: an incidental wake must not claim this post.
    crate::wake::wake_session(&restarted, &host, room_id, root_id)
        .await
        .unwrap();
    assert!(
        host.turn_reqs.lock().unwrap().is_empty(),
        "notify-only post started a turn after reconciliation"
    );
    assert!(live_wakes.is_empty(), "notify-only post queued a wake at delivery");
    assert!(startup_wakes.is_empty(), "notify-only post queued a wake on restart");

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let notice = feed.iter().find(|entry| entry.post.text == text).unwrap();
    assert_eq!(notice.deliveries.len(), 1);
    assert_eq!(notice.deliveries[0].to.session_id(), Some(root_id.as_str()));
    assert!(!notice.deliveries[0].wake);

    let res: DeliverRes = decode(
        inbox_call(
            &restarted,
            &host,
            METHOD_DELIVER,
            json!({ "session_id": root_id, "text": "ordinary check-in", "kind": "checkin", "wake": true }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res, DeliverRes { delivered: true, woke: true });
    assert_eq!(
        *host.wakes.lock().unwrap(),
        vec![(room_id.clone(), root_id.clone())]
    );
    crate::wake::wake_session(&restarted, &host, room_id, root_id)
        .await
        .unwrap();
    let turns = host.turn_reqs.lock().unwrap();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].prompt.contains("ordinary check-in"));
    assert!(turns[0].prompt.contains(text));
}

#[tokio::test]
async fn rooms_session_inbox_does_not_write_dedupe_key_when_notice_append_fails() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let missing = json!({
        "scope_id": "room_missing",
        "text": "job done",
        "kind": "job",
        "wake": true,
        "dedupe_key": "j_fail"
    });
    assert!(inbox_call(&state, &host, METHOD_DELIVER, missing).await.is_err());
    let key = "inbox_dedupe:scope:room_missing:j_fail";
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, key)
            .await
            .unwrap()
            .is_none()
    );
}

fn job_completion_req(session_id: &str, job_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "text": format!("job {job_id} ended"),
        "kind": "job",
        "wake": true,
        "immediate": true,
        "job_completion": { "id": job_id, "status": "finished" }
    })
}

#[tokio::test]
async fn job_completion_enqueues_drains_and_deletes_without_reading_feed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let key = format!("completion/{}/j_ok", lead.session.id);

    *host.log_read_calls.lock().unwrap() = 0;
    let res: DeliverRes = decode(
        inbox_call(
            &state,
            &host,
            METHOD_DELIVER,
            job_completion_req(&lead.session.id, "j_ok"),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res, DeliverRes { delivered: true, woke: true });
    assert_eq!(*host.log_read_calls.lock().unwrap(), 0);
    assert_eq!(host.wakes.lock().unwrap().len(), 1);
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, &key)
            .await
            .unwrap()
            .is_none()
    );
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(
        feed.iter()
            .filter(|e| e.post.text == "job j_ok ended")
            .count(),
        1
    );
}

#[tokio::test]
async fn job_completion_survives_append_failure_and_drains_on_startup_reconcile() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let key = format!("completion/{}/j_append_fail", lead.session.id);

    *host.fail_next_log_append.lock().unwrap() = true;
    let res: DeliverRes = decode(
        inbox_call(
            &state,
            &host,
            METHOD_DELIVER,
            job_completion_req(&lead.session.id, "j_append_fail"),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res, DeliverRes { delivered: true, woke: false });
    assert!(host.wakes.lock().unwrap().is_empty());
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, &key)
            .await
            .unwrap()
            .is_some()
    );

    crate::wake::reconcile_startup(&state, &host).await.unwrap();
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, &key)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        host.wakes
            .lock()
            .unwrap()
            .iter()
            .any(|(r, s)| r == room_id && s == &lead.session.id)
    );
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(
        feed.iter()
            .filter(|e| e.post.text == "job j_append_fail ended")
            .count(),
        1
    );
}

#[tokio::test]
async fn job_completion_delete_failure_redelivers_at_least_once_and_cleans_up() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let key = format!("completion/{}/j_del_fail", lead.session.id);

    *host.fail_delete_key.lock().unwrap() = Some(key.clone());
    let res: DeliverRes = decode(
        inbox_call(
            &state,
            &host,
            METHOD_DELIVER,
            job_completion_req(&lead.session.id, "j_del_fail"),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res, DeliverRes { delivered: true, woke: false });
    assert_eq!(host.wakes.lock().unwrap().len(), 1);
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, &key)
            .await
            .unwrap()
            .is_some()
    );

    *host.fail_delete_key.lock().unwrap() = None;
    crate::wake::reconcile_startup(&state, &host).await.unwrap();
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, &key)
            .await
            .unwrap()
            .is_none()
    );
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(
        feed.iter()
            .filter(|e| e.post.text == "job j_del_fail ended")
            .count(),
        2
    );
}

async fn start_workflow_handler(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    parent_id: &str,
) -> String {
    let handler: crate::ops::StartSessionRes = decode(
        owner_call(
            state,
            host,
            "owner_start_session",
            json!({
                "room_id": room_id,
                "name": "wf-run",
                "parent": parent_id,
                "profile": "test",
                "handler_service": "service.dyna_workflows",
                "handler_owner": "dyna.workflows",
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    handler.session.id
}

#[tokio::test]
async fn handler_completion_retains_key_on_unavailable_handler_and_drains_when_available() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let sid = start_workflow_handler(&state, &host, &created.room.id, &created.root_session.id).await;
    let key = format!("completion/{sid}/j_handler");

    host.handler_results
        .lock()
        .unwrap()
        .push_back(Err(HostError::new("service_not_found", "workflows not mounted")));
    let res: DeliverRes = decode(
        inbox_call(&state, &host, METHOD_DELIVER, job_completion_req(&sid, "j_handler"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(res, DeliverRes { delivered: true, woke: false });
    assert!(store::get_kv::<_, Value>(&host, store::NS_INDEX, &key).await.unwrap().is_some());

    host.handler_results
        .lock()
        .unwrap()
        .push_back(Ok(json!({ "delivered": false, "outcome": "unavailable" })));
    crate::wake::reconcile_startup(&state, &host).await.unwrap();
    assert!(store::get_kv::<_, Value>(&host, store::NS_INDEX, &key).await.unwrap().is_some());

    host.handler_results
        .lock()
        .unwrap()
        .push_back(Ok(json!({ "delivered": true, "outcome": "delivered" })));
    crate::wake::reconcile_startup(&state, &host).await.unwrap();
    assert!(store::get_kv::<_, Value>(&host, store::NS_INDEX, &key).await.unwrap().is_none());
    assert_eq!(host.handler_calls.lock().unwrap().len(), 3);

    let declined_key = format!("completion/{sid}/j_declined");
    host.handler_results
        .lock()
        .unwrap()
        .push_back(Ok(json!({ "delivered": false, "outcome": "declined" })));
    let _ = inbox_call(&state, &host, METHOD_DELIVER, job_completion_req(&sid, "j_declined"))
        .await
        .unwrap();
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, &declined_key)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn legacy_bool_only_false_handler_reply_declines_without_redelivery_on_tick() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let sid = start_workflow_handler(&state, &host, &created.room.id, &created.root_session.id).await;
    let key = format!("completion/{sid}/j_bool_false");

    host.handler_results
        .lock()
        .unwrap()
        .push_back(Ok(json!({ "delivered": false })));
    let _ = inbox_call(
        &state,
        &host,
        METHOD_DELIVER,
        job_completion_req(&sid, "j_bool_false"),
    )
    .await
    .unwrap();
    crate::wake::on_tick(&state, &host).await;
    assert_eq!(host.handler_calls.lock().unwrap().len(), 1);
    assert!(
        store::get_kv::<_, Value>(&host, store::NS_INDEX, &key)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn rooms_session_inbox_link_deliver_and_interrupts() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;

    let delivered: DeliverRes = decode(
        inbox_call(
            &state,
            &host,
            METHOD_LINK_DELIVER,
            json!({
                "session_id": lead.session.id,
                "room_id": room_id,
                "payload": { "text": "from box", "kind": "job", "wake": true, "dedupe_key": "j2" }
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(delivered.delivered && delivered.woke);

    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "stop now", "mentions": ["@lead"]}),
    )
    .await
    .unwrap();

    let interrupt: InterruptPendingRes = decode(
        inbox_call(&state, &host, METHOD_INTERRUPT_PENDING, json!({ "session_id": lead.session.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(interrupt.pending && interrupt.reason.as_deref() == Some("The owner"));

    let link_interrupt: InterruptPendingRes = decode(
        inbox_call(
            &state,
            &host,
            METHOD_LINK_INTERRUPT,
            json!({ "session_id": lead.session.id, "room_id": room_id, "payload": {} }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(link_interrupt, interrupt);
}

#[tokio::test]
async fn rooms_session_tree_returns_ancestors_children_and_scopes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let worker = start_child(&state, &host, room_id, "worker", &lead.session.id).await;

    let worker_node: SessionTreeNode = decode(
        tree_call(&state, &host, METHOD_GET_NODE, json!({ "session_id": worker.session.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(worker_node.scope_id, *room_id);
    assert_eq!(worker_node.name.as_deref(), Some("worker"));
    assert_eq!(worker_node.scope_name.as_deref(), Some(created.room.name.as_str()));
    assert_eq!(worker_node.profile.as_deref(), Some("test"));
    assert_eq!(worker_node.parent_id.as_deref(), Some(lead.session.id.as_str()));
    assert_eq!(
        worker_node.ancestors,
        vec![lead.session.id.clone(), created.root_session.id.clone()]
    );
    assert!(worker_node.children.is_empty() && !worker_node.has_children);

    let root_node: SessionTreeNode = decode(
        tree_call(&state, &host, METHOD_GET_NODE, json!({ "session_id": created.root_session.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(root_node.parent_id.is_none() && root_node.ancestors.is_empty());
    assert_eq!(root_node.name.as_deref(), Some("root"));
    assert_eq!(root_node.children, vec![lead.session.id.clone()]);
    assert!(root_node.has_children);

    let listed: ListNodesRes =
        decode(tree_call(&state, &host, METHOD_LIST_NODES, json!({})).await.unwrap()).unwrap();
    assert_eq!(listed.nodes.len(), 3);

    let scoped: ListNodesRes = decode(
        tree_call(&state, &host, METHOD_LIST_NODES, json!({ "scope_id": room_id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(scoped.nodes.len(), 3);

    let _ = owner_call(
        &state,
        &host,
        "close_session",
        json!({ "room_id": room_id, "session_id": worker.session.id }),
    )
    .await
    .unwrap();
    let lead_after: SessionTreeNode = decode(
        tree_call(&state, &host, METHOD_GET_NODE, json!({ "session_id": lead.session.id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(lead_after.children.is_empty() && lead_after.has_children && lead_after.active);
}

#[tokio::test]
async fn missing_session_metadata_is_not_a_root_at_lookup_or_after_restart() {
    rejects_child_without_ancestry(false, "session_metadata_missing").await;
}

#[tokio::test]
async fn a_thread_recreated_by_old_startup_is_not_a_room_root() {
    rejects_child_without_ancestry(true, "session_parent_missing").await;
}

async fn rejects_child_without_ancestry(recreated: bool, code: &str) {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let child = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let sid = &child.session.id;
    host.sessions.lock().unwrap().remove(sid);
    if recreated {
        crate::session_meta::create_root(&host, sid, &child.session.name)
            .await
            .unwrap();
    }

    for after_restart in [false, true] {
        if after_restart {
            crate::wake::reconcile_startup(&state, &host).await.unwrap();
            assert_eq!(host.sessions.lock().unwrap().contains_key(sid), recreated);
        }

        let node = tree_call(&state, &host, METHOD_GET_NODE, json!({ "session_id": sid }))
            .await
            .unwrap_err();
        let listing = tree_call(&state, &host, METHOD_LIST_NODES, json!({ "scope_id": room_id }))
            .await
            .unwrap_err();
        let session = owner_call(&state, &host, "get_session", json!({ "session_id": sid }))
            .await
            .unwrap_err();
        for error in [node, listing, session] {
            assert_eq!(error.code, code);
            assert!(error.message.contains(sid));
        }
    }
}

#[tokio::test]
async fn rooms_session_seams_include_inactive_and_scope_deliver() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let _ = owner_call(
        &state,
        &host,
        "close_session",
        json!({ "room_id": room_id, "session_id": lead.session.id }),
    )
    .await
    .unwrap();

    let active_only: ListNodesRes = decode(
        tree_call(&state, &host, METHOD_LIST_NODES, json!({ "scope_id": room_id }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(active_only.nodes.len(), 1);

    let all: ListNodesRes = decode(
        tree_call(
            &state,
            &host,
            METHOD_LIST_NODES,
            json!({ "scope_id": room_id, "include_inactive": true }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(all.nodes.len(), 2);
    assert!(all.nodes.iter().any(|n| n.session_id == lead.session.id && !n.active));

    let scope_notice: DeliverRes = decode(
        inbox_call(
            &state,
            &host,
            METHOD_DELIVER,
            json!({ "scope_id": room_id, "text": "waits for owner", "kind": "ops", "wake": false }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(scope_notice, DeliverRes { delivered: true, woke: false });
}

#[tokio::test]
async fn rooms_session_inbox_forwards_immediate_flag() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;

    let _ = inbox_call(
        &state,
        &host,
        METHOD_DELIVER,
        json!({ "session_id": lead.session.id, "text": "batched notice", "kind": "subscription", "wake": true }),
    )
    .await
    .unwrap();
    let _ = inbox_call(
        &state,
        &host,
        METHOD_DELIVER,
        json!({ "session_id": lead.session.id, "text": "urgent hook", "kind": "subscription", "wake": true, "immediate": true }),
    )
    .await
    .unwrap();

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let batched = feed.iter().find(|e| e.post.text == "batched notice").unwrap();
    let urgent = feed.iter().find(|e| e.post.text == "urgent hook").unwrap();
    assert!(batched.deliveries.iter().all(|d| !d.immediate));
    assert!(urgent.deliveries.iter().any(|d| d.immediate));
}
