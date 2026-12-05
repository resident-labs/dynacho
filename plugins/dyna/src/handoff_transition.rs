use dyna_accounts_contracts::{
    AccountProvider, RESET_ACCOUNT_CONVERSATION, ResetAccountConversationReq, SessionBindingRes,
};
use dyna_handoff::{AdmittedTarget, ModelChange, OwnerMatch, Transition, decide_transition};
use dyna_session_contracts::PROFILES_SERVICE;
use nacho_contracts::agent::{ClearReq, ClearRes, LoopCheckpoint};
use nacho_contracts::providers::non_default_account_id;
use nacho_contracts::services;

use crate::handoff_state::{AdmittedTurn, BoundModel, Delivery};
use crate::host::{Host, HostError, call_json, call_void};

pub(crate) fn fresh_reason(
    previous: Option<&AdmittedTurn>,
    checkpoint: Option<&LoopCheckpoint>,
    native: &SessionBindingRes,
    target: &BoundModel,
    acp_direct_tool: Option<&str>,
) -> Option<&'static str> {
    if needs_fresh(previous, checkpoint, native, target) {
        return Some(reason(previous, target, native));
    }
    let previous_tool = previous.and_then(|turn| turn.acp_direct_tool.as_deref());
    (target.runtime.is_some() && previous_tool != acp_direct_tool)
        .then_some("The CLI tool selection changed.")
}

fn needs_fresh(
    previous: Option<&AdmittedTurn>,
    checkpoint: Option<&LoopCheckpoint>,
    native: &SessionBindingRes,
    target: &BoundModel,
) -> bool {
    let Some(previous) = previous else {
        if target.runtime.is_some() {
            return native.in_flight
                || native.unusable
                || native.owner.as_ref().is_none_or(|owner| {
                    owner.provider_id != target.provider || owner.account_id != target.account
                });
        }
        return native.owner.is_some()
            || native.in_flight
            || checkpoint.is_none_or(|cp| {
                cp.messages.is_empty()
                    || cp.model_config.provider != PROFILES_SERVICE
                    || non_default_account_id(cp.model_config.account_id.as_deref()).as_deref()
                        != Some(target.account.as_str())
            });
    };
    let source = &previous.binding;
    let confirmed = if source.runtime.is_some() {
        !native.unusable
            && !matches!(
                previous.delivery,
                Delivery::Pending | Delivery::NativeRefused
            )
            && native.owner.as_ref().is_some_and(|owner| {
                owner.provider_id == source.provider && owner.account_id == source.account
            })
    } else {
        checkpoint.is_some_and(|cp| previous.checkpoint_matches(cp) && !cp.messages.is_empty())
    };
    let owner = if confirmed && !(previous.had_prefix && previous.delivery == Delivery::Unsent) {
        OwnerMatch::Confirmed
    } else {
        OwnerMatch::Unproven
    };
    decide_transition(
        Some(source.transition_binding()),
        AdmittedTarget::Available(target.transition_binding()),
        owner,
        ModelChange::InSession,
    ) == Transition::CreateWithHandoff
}

fn reason(
    previous: Option<&AdmittedTurn>,
    target: &BoundModel,
    native: &SessionBindingRes,
) -> &'static str {
    let Some(previous) = previous else {
        return "Earlier conversation could not be reused safely.";
    };
    if previous.binding.runtime.is_some() && previous.delivery == Delivery::Pending {
        "Previous delivery could not be confirmed. The request was not resent."
    } else if previous.binding.provider != target.provider {
        "The provider changed."
    } else if previous.binding.account != target.account {
        "The account changed."
    } else if native.unusable || previous.delivery == Delivery::NativeRefused {
        "The CLI could not continue the previous conversation."
    } else {
        "Earlier conversation could not be reused safely."
    }
}

pub(crate) async fn reset<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    outgoing: Option<&AccountProvider>,
    native: &SessionBindingRes,
) -> Result<(), HostError> {
    if native.in_flight {
        return Err(HostError::new(
            "context_handoff_background_work",
            "Cannot change conversations while the current provider is running work. Try again after it settles.",
        ));
    }
    clear_loop(host, session_id).await?;
    reset_native(host, session_id, outgoing, native).await
}

pub(crate) fn busy_clear() -> HostError {
    HostError::new(
        "session_busy",
        "Wait for the active turn to settle before clearing context.",
    )
}

pub(crate) async fn clear_loop<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let request = ClearReq {
        session_id: session_id.to_owned(),
    };
    call_json::<_, _, ClearRes>(host, services::LOOP, "clear", &request)
        .await
        .map_err(|error| {
            if error.code == "session_busy" {
                busy_clear()
            } else {
                error
            }
        })?;
    Ok(())
}

pub(crate) async fn reset_native<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    outgoing: Option<&AccountProvider>,
    native: &SessionBindingRes,
) -> Result<(), HostError> {
    if let (Some(provider), Some(owner)) = (outgoing, &native.owner) {
        let request = ResetAccountConversationReq {
            session_id: session_id.to_owned(),
            provider_id: owner.provider_id.clone(),
            account_id: owner.account_id.clone(),
        };
        call_void(
            host,
            &provider.service,
            RESET_ACCOUNT_CONVERSATION,
            &request,
        )
        .await?;
    }
    Ok(())
}
