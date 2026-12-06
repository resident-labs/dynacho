use std::future::Future;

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
use crate::store::{self, CONSUMED_EXTRA_TTL_MS, InboxEventRecord, NS_INDEX, SINK_TTL_MS};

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

async fn resolve_deliver_target<H: Host + ?Sized>(
    host: &H,
    req: &DeliverReq,
) -> Result<(String, Option<String>, String), HostError> {
    let session_id = req.session_id.trim();
    if !session_id.is_empty() {
        let Some(room_id) = store::get_session_room(host, session_id).await? else {
            return Err(HostError::new(
                "session_not_found",
                format!("session '{session_id}' is not registered in any room"),
            ));
        };
        return Ok((room_id, Some(session_id.to_owned()), session_id.to_owned()));
    }
    let scope_id = req
        .scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HostError::new(
                "invalid_input",
                "session_id or scope_id and text or attachments are required",
            )
        })?;
    if store::get_meta(host, scope_id).await?.is_none() {
        return Err(HostError::new(
            "room_not_found",
            format!("room '{scope_id}' not found"),
        ));
    }
    Ok((scope_id.to_owned(), None, format!("scope:{scope_id}")))
}

async fn deliver<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: DeliverReq,
) -> Result<DeliverRes, HostError> {
    if req.text.trim().is_empty() && req.attachments.is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "session_id or scope_id and text or attachments are required",
        ));
    }
    if let Some(job) = req.job_completion.as_ref() {
        if req.session_id.is_empty() || !req.wake || job.id.is_empty() {
            return Err(HostError::new(
                "invalid_input",
                "job completion requires a session ID, job ID and wake",
            ));
        }
        let dedupe_key = format!("inbox_dedupe:{}:{}", req.session_id, job.id);
        return deliver_job_once(state, host, &req.session_id, &dedupe_key, async {
            crate::job_wait::post_completion(state, host, &req, job).await
        })
        .await;
    }
    let (room_id, target_session_id, dedupe_scope) = resolve_deliver_target(host, &req).await?;
    let tx_id = req
        .dedupe_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned);
    if let Some(tx_id) = tx_id {
        let now = host.now_ms();
        store::prune_expired_inbox_events(host, &dedupe_scope, now).await;
        let record = InboxEventRecord {
            room_id,
            target_session_id,
            text: req.text,
            wake: req.wake,
            immediate: req.immediate,
            attachments: req.attachments,
            expires_at_ms: now.saturating_add(SINK_TTL_MS),
        };
        store::put_inbox_event(host, &dedupe_scope, &tx_id, &record).await?;
        return consume_inbox_event(state, host, &dedupe_scope, &tx_id).await;
    }
    let has_target = target_session_id.is_some();
    post_inbox_notice(state, host, (room_id, target_session_id), (req.text, req.immediate, req.attachments)).await?;
    Ok(DeliverRes {
        delivered: true,
        woke: has_target && req.wake,
    })
}

async fn post_inbox_notice<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    target: (String, Option<String>),
    content: (String, bool, Vec<AttachmentRef>),
) -> Result<(), HostError> {
    let (room_id, target_session_id) = target;
    let (text, immediate, attachments) = content;
    ops::post_notice(
        state,
        host,
        PostNoticeReq {
            room_id,
            target_session_id,
            text,
            notice_kind: None,
            client_id: None,
            immediate,
            attachments,
        },
    )
    .await?;
    Ok(())
}

pub(crate) async fn consume_inbox_event<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    scope: &str,
    tx_id: &str,
) -> Result<DeliverRes, HostError> {
    let _guard = state
        .gate(&format!("inbox_consume:{scope}"))
        .hold_owned()
        .await;
    let now = host.now_ms();
    store::prune_expired_inbox_consumed(host, scope, now).await;
    let Some(record) = store::get_inbox_event(host, scope, tx_id).await? else {
        return Ok(DeliverRes {
            delivered: false,
            woke: false,
        });
    };
    if record.expires_at_ms <= now || store::is_inbox_consumed(host, scope, tx_id, now).await? {
        return Ok(DeliverRes {
            delivered: false,
            woke: false,
        });
    }
    let consumed_expires = record.expires_at_ms.saturating_add(CONSUMED_EXTRA_TTL_MS);
    store::mark_inbox_consumed(host, scope, tx_id, consumed_expires).await?;
    let has_target = record.target_session_id.is_some();
    ops::post_notice(
        state,
        host,
        PostNoticeReq {
            room_id: record.room_id,
            target_session_id: record.target_session_id,
            text: record.text,
            notice_kind: None,
            client_id: None,
            immediate: record.immediate,
            attachments: record.attachments,
        },
    )
    .await?;
    Ok(DeliverRes {
        delivered: true,
        woke: has_target && record.wake,
    })
}

async fn deliver_job_once<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    scope: &str,
    key: &str,
    deliver: impl Future<Output = Result<DeliverRes, HostError>>,
) -> Result<DeliverRes, HostError> {
    let _guard = state
        .gate(&format!("inbox_dedupe:{scope}"))
        .hold_owned()
        .await;
    let existing = store::get_kv::<H, Value>(host, NS_INDEX, key).await?;
    if matches!(existing, Some(val) if !val.is_null()) {
        return Ok(DeliverRes {
            delivered: false,
            woke: false,
        });
    }
    let res = deliver.await?;
    if res.delivered {
        store::put_kv(host, NS_INDEX, key, &true).await?;
    }
    Ok(res)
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
            scope_id: None,
            text: payload.text,
            kind: payload.kind,
            wake: payload.wake,
            immediate: payload.immediate,
            dedupe_key: payload.dedupe_key,
            job_completion: None,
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
            since_ms: req.since_ms,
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
            since_ms: None,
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
            format!(
                "session '{}' is not open in room '{room_id}'",
                req.session_id
            ),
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
            if !req.include_inactive && session.state == SessionState::Closed {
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
    let session = room.sessions.get(session_id)?;
    let parent_id = session.parent.clone();
    let mut ancestors = Vec::new();
    let mut cur = session.parent.as_deref();
    while let Some(parent) = cur {
        if parent == session_id || ancestors.iter().any(|seen| seen == parent) {
            break;
        }
        ancestors.push(parent.to_owned());
        cur = room.sessions.get(parent).and_then(|s| s.parent.as_deref());
    }
    let mut children: Vec<String> = room
        .sessions
        .values()
        .filter(|s| s.state != SessionState::Closed && s.parent.as_deref() == Some(session_id))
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
        active: session.state != SessionState::Closed,
    })
}
