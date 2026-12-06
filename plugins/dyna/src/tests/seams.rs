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
    assert!(
        !store::is_inbox_consumed(&host, "scope:room_missing", "j_fail", 0)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn rooms_session_inbox_two_puts_before_consume_and_consume_then_retry() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let rec = store::InboxEventRecord {
        room_id: room_id.clone(),
        target_session_id: Some(lead.session.id.clone()),
        text: "pr opened".to_owned(),
        wake: true,
        immediate: true,
        attachments: Vec::new(),
        expires_at_ms: 1_700_000_000_000 + store::SINK_TTL_MS,
    };
    store::put_inbox_event(&host, &lead.session.id, "tx1", &rec)
        .await
        .unwrap();
    store::put_inbox_event(&host, &lead.session.id, "tx1", &rec)
        .await
        .unwrap();

    let first = crate::seams::consume_inbox_event(&state, &host, &lead.session.id, "tx1")
        .await
        .unwrap();
    assert_eq!(first, DeliverRes { delivered: true, woke: true });

    let req = json!({
        "session_id": lead.session.id,
        "text": "pr opened",
        "kind": "github",
        "wake": true,
        "dedupe_key": "tx1"
    });
    let retry: DeliverRes =
        decode(inbox_call(&state, &host, METHOD_DELIVER, req).await.unwrap()).unwrap();
    assert_eq!(retry, DeliverRes { delivered: false, woke: false });

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert_eq!(feed.iter().filter(|e| e.post.text == "pr opened").count(), 1);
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
