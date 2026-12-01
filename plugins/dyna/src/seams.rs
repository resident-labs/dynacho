use dyna_room::api::RoomTree;
use dyna_room::types::SessionState;
use dyna_session_contracts::{
    AttachmentRef, DeliverReq, DeliverRes, GetNodeReq, InterruptPendingReq, InterruptPendingRes,
    ListNodesReq, ListNodesRes, METHOD_DELIVER, METHOD_GET_NODE, METHOD_INTERRUPT_PENDING,
    METHOD_LINK_DELIVER, METHOD_LINK_INTERRUPT, METHOD_LIST_NODES, SESSION_INBOX, SESSION_TREE,
    SessionTreeNode,
};
use serde::Deserialize;
use serde_json::Value;

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode, encode};
use crate::interrupt::{self, InterruptReq, Sender};
use crate::link::LinkEnvelope;
use crate::ops::{self, PostNoticeReq};
use crate::store::{self, NS_INDEX};

#[derive(Debug, Deserialize)]
struct LinkDeliverPayload {
    text: String,
    #[serde(default)]
    kind: String,
    #[serde(default = "default_true")]
    wake: bool,
    #[serde(default)]
    immediate: bool,
    #[serde(default)]
    dedupe_key: Option<String>,
    #[serde(default)]
    attachments: Vec<AttachmentRef>,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn dispatch_inbox<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        METHOD_DELIVER => encode(&deliver(state, host, decode(input)?).await?),
        METHOD_INTERRUPT_PENDING => encode(&interrupt_pending(host, decode(input)?).await?),
        METHOD_LINK_DELIVER => encode(&link_deliver(state, host, decode(input)?).await?),
        METHOD_LINK_INTERRUPT => encode(&link_interrupt(host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SESSION_INBOX}.{method}"),
        )),
    }
}

pub(crate) async fn dispatch_tree<H: Host + ?Sized>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        METHOD_GET_NODE => encode(&get_node(host, decode(input)?).await?),
        METHOD_LIST_NODES => encode(&list_nodes(host, decode_or_default(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SESSION_TREE}.{method}"),
        )),
    }
}

fn decode_or_default<T: serde::de::DeserializeOwned + Default>(
    value: Value,
) -> Result<T, HostError> {
    if value.is_null() {
        return Ok(T::default());
    }
    decode(value)
}

async fn deliver<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: DeliverReq,
) -> Result<DeliverRes, HostError> {
    let session_id = req.session_id.trim();
    if session_id.is_empty() || (req.text.trim().is_empty() && req.attachments.is_empty()) {
        return Err(HostError::new(
            "invalid_input",
            "session_id and text or attachments are required",
        ));
    }
    let Some(room_id) = store::get_session_room(host, session_id).await? else {
        return Err(HostError::new(
            "session_not_found",
            format!("session '{session_id}' is not registered in any room"),
        ));
    };
    let dedupe_key = req
        .dedupe_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| format!("inbox_dedupe:{session_id}:{k}"));
    if let Some(key) = &dedupe_key {
        let _guard = state.gate(&format!("inbox_dedupe:{session_id}")).hold_owned().await;
        if has_dedupe(host, key).await? {
            return Ok(DeliverRes {
                delivered: false,
                woke: false,
            });
        }
        store::put_kv(host, NS_INDEX, key, &true).await?;
    }
    let posted = ops::post_notice(
        state,
        host,
        PostNoticeReq {
            room_id,
            target_session_id: Some(session_id.to_owned()),
            text: req.text,
            notice_kind: None,
            client_id: None,
            immediate: req.immediate,
            attachments: req.attachments,
        },
    )
    .await;
    if let Err(err) = posted {
        if let Some(key) = &dedupe_key {
            let _ = store::del_kv(host, NS_INDEX, key).await;
        }
        return Err(err);
    }
    Ok(DeliverRes {
        delivered: true,
        woke: req.wake,
    })
}

async fn has_dedupe<H: Host + ?Sized>(host: &H, key: &str) -> Result<bool, HostError> {
    let existing = store::get_kv::<H, Value>(host, NS_INDEX, key).await?;
    Ok(matches!(existing, Some(val) if !val.is_null()))
}

async fn link_deliver<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    env: LinkEnvelope,
) -> Result<DeliverRes, HostError> {
    let payload: LinkDeliverPayload = decode(env.payload)?;
    deliver(
        state,
        host,
        DeliverReq {
            session_id: env.session_id,
            text: payload.text,
            kind: payload.kind,
            wake: payload.wake,
            immediate: payload.immediate,
            dedupe_key: payload.dedupe_key,
            attachments: payload.attachments,
        },
    )
    .await
}

async fn interrupt_pending<H: Host + ?Sized>(
    host: &H,
    req: InterruptPendingReq,
) -> Result<InterruptPendingRes, HostError> {
    let res = interrupt::interrupt_pending(
        host,
        InterruptReq {
            session_id: req.session_id,
        },
    )
    .await?;
    let reason = res.from.map(format_sender_reason);
    Ok(InterruptPendingRes {
        pending: reason.is_some(),
        reason,
    })
}

async fn link_interrupt<H: Host + ?Sized>(
    host: &H,
    env: LinkEnvelope,
) -> Result<InterruptPendingRes, HostError> {
    interrupt_pending(
        host,
        InterruptPendingReq {
            session_id: env.session_id,
        },
    )
    .await
}

fn format_sender_reason(sender: Sender) -> String {
    match sender.kind {
        "owner" => "The owner".to_owned(),
        "parent" => format!("Your parent {}", sender.name),
        _ => format!("{}, above you,", sender.name),
    }
}

async fn get_node<H: Host + ?Sized>(
    host: &H,
    req: GetNodeReq,
) -> Result<SessionTreeNode, HostError> {
    let Some(room_id) = store::get_session_room(host, &req.session_id).await? else {
        return Err(HostError::new(
            "session_not_found",
            format!("session '{}' is not registered in any room", req.session_id),
        ));
    };
    let room = ops::load_tree(host, &room_id).await?;
    let scope_name = ops::get_room(host, &room_id)
        .await
        .ok()
        .map(|meta| meta.name)
        .filter(|name| !name.is_empty());
    build_node(&room_id, scope_name.as_deref(), &room, &req.session_id).ok_or_else(|| {
        HostError::new(
            "session_not_found",
            format!("session '{}' is not open in room '{room_id}'", req.session_id),
        )
    })
}

async fn list_nodes<H: Host + ?Sized>(
    host: &H,
    req: ListNodesReq,
) -> Result<ListNodesRes, HostError> {
    let rooms: Vec<(String, Option<String>)> = match req.scope_id {
        Some(room_id) => {
            let name = ops::get_room(host, &room_id)
                .await
                .ok()
                .map(|meta| meta.name)
                .filter(|n| !n.is_empty());
            vec![(room_id, name)]
        }
        None => ops::list_rooms(host)
            .await?
            .rooms
            .into_iter()
            .map(|r| {
                let name = (!r.name.is_empty()).then_some(r.name);
                (r.id, name)
            })
            .collect(),
    };
    let mut nodes = Vec::new();
    for (room_id, scope_name) in rooms {
        let room = ops::load_tree(host, &room_id).await?;
        for session in room.sessions.values() {
            if session.state == SessionState::Closed {
                continue;
            }
            if let Some(node) = build_node(&room_id, scope_name.as_deref(), &room, &session.id) {
                nodes.push(node);
            }
        }
    }
    nodes.sort_by(|a, b| {
        a.scope_id
            .cmp(&b.scope_id)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(ListNodesRes { nodes })
}

fn build_node(
    room_id: &str,
    scope_name: Option<&str>,
    room: &RoomTree,
    session_id: &str,
) -> Option<SessionTreeNode> {
    let tree = room.tree();
    if !tree.contains(session_id) {
        return None;
    }
    let session = room.sessions.get(session_id)?;
    let parent_id = tree.parent(session_id).map(str::to_owned);
    let mut ancestors = Vec::new();
    let mut cur = session_id;
    while let Some(parent) = tree.parent(cur) {
        if ancestors.iter().any(|seen| seen == parent) {
            break;
        }
        ancestors.push(parent.to_owned());
        cur = parent;
    }
    let mut children: Vec<String> = room
        .sessions
        .values()
        .filter(|s| s.state != SessionState::Closed && tree.parent(&s.id) == Some(session_id))
        .map(|s| s.id.clone())
        .collect();
    children.sort();
    let has_children = room
        .sessions
        .values()
        .any(|s| s.parent.as_deref() == Some(session_id));
    let name = (!session.name.is_empty()).then(|| session.name.clone());
    let profile = (!session.profile.trim().is_empty()).then(|| session.profile.clone());
    Some(SessionTreeNode {
        session_id: session_id.to_owned(),
        scope_id: room_id.to_owned(),
        name,
        scope_name: scope_name.map(str::to_owned),
        profile,
        parent_id,
        ancestors,
        children,
        has_children,
    })
}
