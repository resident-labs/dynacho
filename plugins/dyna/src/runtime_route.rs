use serde_json::json;

use crate::api::RoomsState;
use crate::host::{Host, call_json};
use crate::manifest::RUNTIMES_SERVICE;
use crate::models::{SessionRecord, box_runtime};
use crate::store;

pub(crate) fn normalize_runtime(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|rt| !rt.is_empty())
        .map(str::to_owned)
}

async fn configured_default_runtime<H: Host + ?Sized>(host: &H) -> Option<String> {
    let listed = call_json::<_, _, nacho_contracts::runtime::ListRuntimesRes>(
        host,
        RUNTIMES_SERVICE,
        "list",
        &serde_json::Value::Null,
    )
    .await
    .ok()?;
    let default_id = listed.default_runtime_id.trim();
    if default_id.is_empty() || default_id == "local" {
        return None;
    }
    Some(default_id.to_owned())
}

async fn resolve_sandbox_runtime<H: Host + ?Sized>(
    host: &H,
    sess: &SessionRecord,
    room_runtime: Option<&str>,
    remote_runtime: Option<&str>,
) -> Option<String> {
    if let Some(rt) = normalize_runtime(sess.runtime.as_deref()) {
        return (rt != "local").then_some(rt);
    }
    if sess.host.trim() == "local" {
        return None;
    }
    if let Some(rt) = normalize_runtime(room_runtime) {
        return (rt != "local").then_some(rt);
    }
    if let Some(default_rt) = configured_default_runtime(host).await {
        return Some(default_rt);
    }
    box_runtime(remote_runtime, &sess.host).map(str::to_owned)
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
    let sandbox_rt = resolve_sandbox_runtime(host, sess, room_runtime, remote_runtime).await;
    set_thread_runtime(host, &sess.id, "local").await;
    let sandbox = sandbox_rt.as_deref().unwrap_or("local");
    set_thread_sandbox(host, &sess.id, sandbox).await;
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

pub(crate) async fn set_thread_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    runtime_id: &str,
) {
    let _ = host
        .call(
            RUNTIMES_SERVICE,
            "set_thread_sandbox",
            json!({ "session_id": session_id, "runtime_id": runtime_id }),
        )
        .await;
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
