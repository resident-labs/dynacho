use dyna_accounts_contracts::{AccountProvider, SessionBindingRes};
use dyna_room::types::SessionState;
use nacho_contracts::agent::{LoopCheckpoint, LoopPhase};
use nacho_contracts::commands::RunCommandRes;
use nacho_contracts::services;
use nacho_contracts::tools::{TurnStatusReq, TurnStatusRes};
use serde::{Deserialize, Serialize};

use crate::api::RoomsState;
use crate::host::{Host, HostError, call_json};
use crate::store::{NS_SESS, del_kv, get_kv, put_kv, sess_key};
use crate::{fold, handoff_admission, handoff_state, handoff_transition, history, profile};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "seq")]
enum Boundary {
    Pending(u64),
    Applied(u64),
}

impl Boundary {
    fn seq(self) -> u64 {
        match self {
            Self::Pending(seq) | Self::Applied(seq) => seq,
        }
    }
}

fn key(session_id: &str) -> String {
    format!("handoff_boundary/{session_id}")
}

pub(crate) async fn clear_context<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
) -> RunCommandRes {
    let result = request_clear(state, host, session_id).await;
    let (banner, error) = match result {
        Ok(()) => (
            Some("Conversation context cleared. Session history is still available.".to_owned()),
            None,
        ),
        Err(error) => (None, Some(error.message)),
    };
    RunCommandRes {
        found: true,
        prompt: None,
        banner,
        error,
    }
}

async fn request_clear<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let _session = state.gate(&sess_key(session_id)).hold_owned().await;
    let session = profile::get_session(host, session_id).await?;
    if session.state == SessionState::Closed {
        return Err(HostError::new(
            "session_closed",
            "Cannot clear a closed session.",
        ));
    }
    if fold::standing(host, session_id).await?.busy {
        return Err(HostError::new(
            "session_busy",
            "Wait for the active turn to settle before clearing context.",
        ));
    }
    let (provider, native) = idle_reset_target(host, session_id).await?;
    let key = key(session_id);
    let previous: Option<Boundary> = get_kv(host, NS_SESS, &key).await?;
    let after = previous.map_or(0, Boundary::seq);
    let events = history::read_all_after(host, session_id, after).await?;
    let seq = events.last().map_or(after, |event| event.seq);
    put_kv(host, NS_SESS, &key, &Boundary::Pending(seq)).await?;
    if let Err(error) = handoff_transition::clear_loop(host, session_id).await {
        if error.code == "session_busy" {
            match previous {
                Some(boundary) => put_kv(host, NS_SESS, &key, &boundary).await?,
                None => del_kv(host, NS_SESS, &key).await?,
            }
        }
        return Err(error);
    }
    handoff_transition::reset_native(host, session_id, provider.as_ref(), &native).await?;
    put_kv(host, NS_SESS, &key, &Boundary::Applied(seq)).await
}

async fn idle_reset_target<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(Option<AccountProvider>, SessionBindingRes), HostError> {
    let request = TurnStatusReq {
        session_id: session_id.to_owned(),
    };
    let status: TurnStatusRes = call_json(host, services::LOOP, "turn_status", &request).await?;
    let checkpoint = handoff_admission::checkpoint(host, session_id).await?;
    if status.running
        || checkpoint.as_ref().is_some_and(|cp| {
            matches!(
                cp.phase,
                LoopPhase::PendingModel | LoopPhase::PendingExec { .. }
            )
        })
    {
        return Err(handoff_transition::busy_clear());
    }
    let (provider, native) = reset_target(host, session_id, checkpoint.as_ref()).await?;
    if native.in_flight {
        return Err(handoff_transition::busy_clear());
    }
    Ok((provider, native))
}

pub(crate) async fn ensure<H: Host + ?Sized>(host: &H, session_id: &str) -> Result<u64, HostError> {
    let key = key(session_id);
    match get_kv(host, NS_SESS, &key).await? {
        Some(Boundary::Pending(seq)) => {
            let checkpoint = handoff_admission::checkpoint(host, session_id).await?;
            let (provider, native) = reset_target(host, session_id, checkpoint.as_ref()).await?;
            handoff_transition::reset(host, session_id, provider.as_ref(), &native).await?;
            put_kv(host, NS_SESS, &key, &Boundary::Applied(seq)).await?;
            Ok(seq)
        }
        Some(Boundary::Applied(seq)) => Ok(seq),
        None => {
            let events = history::read_all_after(host, session_id, 0).await?;
            let seq = events.last().map_or(0, |event| event.seq);
            put_kv(host, NS_SESS, &key, &Boundary::Applied(seq)).await?;
            Ok(seq)
        }
    }
}

async fn reset_target<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    checkpoint: Option<&LoopCheckpoint>,
) -> Result<(Option<AccountProvider>, SessionBindingRes), HostError> {
    let last = handoff_state::read(host, session_id)
        .await?
        .filter(|turn| turn.binding.runtime.is_some());
    if last.is_none() && checkpoint.is_none() {
        return Ok((None, SessionBindingRes::default()));
    }
    let providers = handoff_admission::providers(host).await?;
    let source = if let Some(last) = last {
        Some(handoff_admission::provider(
            &providers,
            &last.binding.provider,
        )?)
    } else {
        checkpoint.and_then(|cp| {
            providers.iter().find(|provider| {
                provider.runtime_id.is_some() && provider.id == cp.model_config.provider
            })
        })
    };
    let Some(source) = source else {
        return Ok((None, SessionBindingRes::default()));
    };
    let native = handoff_state::native(host, session_id, source).await?;
    let owner = native
        .owner
        .as_ref()
        .map(|owner| {
            handoff_admission::provider(&providers, &owner.provider_id).and_then(|provider| {
                if provider.runtime_id.is_some() && provider.service == source.service {
                    Ok(provider.clone())
                } else {
                    Err(HostError::new(
                        "conversation_owner_mismatch",
                        "Could not verify the current CLI conversation owner.",
                    ))
                }
            })
        })
        .transpose()?;
    Ok((owner, native))
}
