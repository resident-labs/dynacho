use dyna_room::api::{
    FeedEntry, ListRoomsRes, ListSessionsRes, OwnerDmReq, OwnerPendingReq, OwnerPostReq, PostRes,
    ReadFeedReq, ReadFeedTailReq, ReadFeedTailRes, SetPausedReq,
};
use dyna_room::handoff::{HandoffMarkersReq, HandoffMarkersRes};
use dyna_room::input_provenance::{InputProvenanceReq, InputProvenanceRes};
use nacho_contracts::commands::RunCommandRes;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::manifest::ROOMS_SERVICE;

pub(crate) async fn list_rooms<H: Host + ?Sized>(host: &H) -> Result<ListRoomsRes, HostError> {
    call_json(host, ROOMS_SERVICE, "list_rooms", &json!({})).await
}

pub(crate) async fn list_sessions<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<ListSessionsRes, HostError> {
    call_json(
        host,
        ROOMS_SERVICE,
        "list_sessions",
        &json!({ "room_id": room_id }),
    )
    .await
}

pub(crate) async fn read_feed<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    after_seq: u64,
    limit: Option<usize>,
) -> Result<Vec<FeedEntry>, HostError> {
    let req = ReadFeedReq {
        room_id: room_id.to_owned(),
        after_seq,
        limit,
    };
    call_json(host, ROOMS_SERVICE, "read_feed", &req).await
}

pub(crate) async fn read_feed_tail<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    limit: usize,
    feed_only: bool,
) -> Result<ReadFeedTailRes, HostError> {
    let req = ReadFeedTailReq {
        room_id: room_id.to_owned(),
        limit,
        feed_only,
    };
    call_json(host, ROOMS_SERVICE, "read_feed_tail", &req).await
}

pub(crate) async fn owner_pending<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Vec<FeedEntry>, HostError> {
    let req = OwnerPendingReq {
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
    };
    call_json(host, ROOMS_SERVICE, "owner_pending", &req).await
}

pub(crate) async fn owner_dm_notice<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
) -> Result<Option<FeedEntry>, HostError> {
    let req = OwnerPendingReq {
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
    };
    call_json(host, ROOMS_SERVICE, "owner_dm_notice", &req).await
}

pub(crate) async fn owner_post<H: Host + ?Sized>(
    host: &H,
    req: &OwnerPostReq,
) -> Result<PostRes, HostError> {
    call_json(host, ROOMS_SERVICE, "owner_post", req).await
}

pub(crate) async fn owner_dm<H: Host + ?Sized>(
    host: &H,
    req: &OwnerDmReq,
) -> Result<PostRes, HostError> {
    call_json(host, ROOMS_SERVICE, "owner_dm", req).await
}

pub(crate) async fn owner_set_paused<H: Host + ?Sized>(
    host: &H,
    req: &SetPausedReq,
) -> Result<Value, HostError> {
    call_json(host, ROOMS_SERVICE, "owner_set_paused", req).await
}

pub(crate) async fn owner_set_profile<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    profile: &str,
) -> Result<Value, HostError> {
    call_json(
        host,
        ROOMS_SERVICE,
        "owner_set_profile",
        &json!({ "room_id": room_id, "session_id": session_id, "profile": profile }),
    )
    .await
}

pub(crate) async fn owner_set_session_runtime<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    runtime: Option<&str>,
) -> Result<Value, HostError> {
    call_json(
        host,
        ROOMS_SERVICE,
        "owner_set_session_runtime",
        &json!({ "room_id": room_id, "session_id": session_id, "runtime": runtime }),
    )
    .await
}

pub(crate) async fn get_handoff_markers<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    seqs: &[u64],
) -> Result<HandoffMarkersRes, HostError> {
    let req = HandoffMarkersReq {
        session_id: session_id.to_owned(),
        seqs: seqs.to_vec(),
    };
    call_json(host, ROOMS_SERVICE, "get_handoff_markers", &req).await
}

pub(crate) async fn get_input_provenance<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    after_mark_seq: u64,
    limit: Option<usize>,
) -> Result<InputProvenanceRes, HostError> {
    let req = InputProvenanceReq {
        session_id: session_id.to_owned(),
        after_mark_seq,
        limit,
    };
    call_json(host, ROOMS_SERVICE, "get_input_provenance", &req).await
}

pub(crate) async fn clear_context<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<RunCommandRes, HostError> {
    call_json(
        host,
        ROOMS_SERVICE,
        "clear_context",
        &json!({ "session_id": session_id }),
    )
    .await
}
