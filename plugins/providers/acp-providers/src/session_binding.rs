use dyna_accounts_contracts::{
    NativeSessionOwner, PromptDelivery, PromptOutcome, SessionBindingReq, SessionBindingRes,
};

use crate::host::{Host, HostError, kv_delete, kv_get, kv_put};
use crate::manifest::NS;
use crate::supervisor::{Supervisor, persisted_acp_session};

pub(crate) async fn read<H: Host + ?Sized>(
    supervisor: &Supervisor,
    host: &H,
    req: SessionBindingReq,
) -> Result<SessionBindingRes, HostError> {
    let id = &req.session_id;
    let live = supervisor.get(id);
    let owner = match persisted_acp_session(host, id).await? {
        Some(record) => record.verified_owner(host, live.as_ref()).await?,
        None => live.as_ref().map(|session| session.owner()),
    };
    let abandoned_native = abandoned(host, id).await?;
    let unusable = abandoned_native
        .as_ref()
        .is_some_and(|abandoned| owner.as_ref().is_none_or(|current| current == abandoned));
    Ok(SessionBindingRes {
        owner,
        abandoned_native,
        unusable,
        in_flight: live.is_some_and(|session| session.is_in_flight()),
        last_prompt: kv_get(host, NS, &prompt_key(id)).await?,
    })
}

pub(crate) async fn abandoned<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<NativeSessionOwner>, HostError> {
    kv_get(host, NS, &abandoned_key(session_id)).await
}

pub(crate) async fn abandon<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    owner: &NativeSessionOwner,
) -> Result<(), HostError> {
    kv_put(host, NS, &abandoned_key(session_id), owner).await
}

pub(crate) async fn clear_abandonment<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    kv_delete(host, NS, &abandoned_key(session_id)).await
}

pub(crate) async fn record_prompt<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
    outcome: PromptOutcome,
) -> Result<(), HostError> {
    kv_put(
        host,
        NS,
        &prompt_key(session_id),
        &PromptDelivery { turn_id, outcome },
    )
    .await
}

pub(crate) async fn clear_prompt<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    kv_delete(host, NS, &prompt_key(session_id)).await
}

fn abandoned_key(session_id: &str) -> String {
    format!("abandoned_native:{session_id}")
}

fn prompt_key(session_id: &str) -> String {
    format!("last_prompt:{session_id}")
}
