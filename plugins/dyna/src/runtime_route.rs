use nacho_contracts::compute::SetSessionComputeReq;
use nacho_contracts::services;
use serde_json::json;

use crate::api::RoomsState;
use crate::host::{Host, call_void};
use crate::manifest::RUNTIMES_SERVICE;
use crate::models::SessionRecord;
use crate::store;

pub(crate) fn normalize_runtime(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|rt| !rt.is_empty() && !rt.eq_ignore_ascii_case("local"))
        .map(str::to_owned)
}

fn resolve_compute_provider(
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) -> Option<String> {
    normalize_runtime(sess.runtime.as_deref())
        .or_else(|| normalize_runtime(room_runtime))
        .or_else(|| normalize_runtime(remote_runtime))
}

pub(crate) async fn bind_session_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) {
    rebind_session_runtime(host, sess, room_runtime, remote_runtime).await;
}

pub(crate) async fn rebind_session_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) {
    set_thread_runtime(host, &sess.id, "local").await;
    let provider_id = resolve_compute_provider(sess, room_runtime, remote_runtime);
    set_session_compute(host, &sess.id, provider_id).await;
}

pub(crate) async fn rebind_session_in_room<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
) {
    let Ok(Some(meta)) = store::get_meta(host, room_id).await else {
        return;
    };
    let Ok(Some(tree)) = store::get_tree(host, room_id).await else {
        return;
    };
    let Some(sess) = tree.sessions.get(session_id) else {
        return;
    };
    rebind_session_runtime(
        host,
        sess,
        meta.runtime.as_deref(),
        state.config.remote_runtime.as_deref(),
    )
    .await;
}

pub(crate) async fn set_session_compute<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    provider_id: Option<String>,
) {
    let req = SetSessionComputeReq {
        session_id: session_id.to_owned(),
        provider_id,
    };
    let _ = call_void(host, services::COMPUTE, "set_session_compute", &req).await;
}

pub(crate) async fn set_thread_runtime<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    runtime_id: &str,
) {
    let _ = host
        .call(
            RUNTIMES_SERVICE,
            "set_thread_runtime",
            json!({ "session_id": session_id, "runtime_id": runtime_id }),
        )
        .await;
}
