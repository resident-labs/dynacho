use dyna_accounts_contracts::{
    AccountProvider, PromptOutcome, PromptRefusalReason, SESSION_BINDING, SessionBindingReq,
    SessionBindingRes,
};
use dyna_handoff::Binding;
use nacho_contracts::agent::LoopCheckpoint;
use nacho_contracts::llm::ReasoningEffort;
use serde::{Deserialize, Serialize};

use crate::handoff_admission::checkpoint;
use crate::host::{Host, HostError, call_json};
use crate::models::ActiveTurn;
use crate::store::{NS_SESS, get_kv, put_kv};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct BoundModel {
    pub provider: String,
    pub model: String,
    pub account: String,
    pub reasoning: Option<ReasoningEffort>,
    pub runtime: Option<String>,
}

impl BoundModel {
    pub(crate) fn transition_binding(&self) -> Binding<'_> {
        Binding {
            provider: &self.provider,
            account: &self.account,
            model: &self.model,
            reasoning_effort: self.reasoning.map(effort_name),
            runtime: self.runtime.as_deref().unwrap_or("api"),
            workspace: "",
        }
    }
}

fn effort_name(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "off",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Extra => "extra",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Delivery {
    Unsent,
    NativeRefused,
    Pending,
    Inline,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct AdmittedTurn {
    pub binding: BoundModel,
    pub room_turn_id: String,
    pub loop_turn_id: u64,
    pub route_provider: String,
    pub route_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_direct_tool: Option<String>,
    pub delivery: Delivery,
    pub had_prefix: bool,
}

impl AdmittedTurn {
    pub(crate) fn checkpoint_matches(&self, cp: &LoopCheckpoint) -> bool {
        let config = &cp.model_config;
        cp.turn_id == self.loop_turn_id
            && config.provider == self.route_provider
            && config.model == self.route_model
            && config.account_id.as_deref().unwrap_or_default() == self.binding.account
    }
}

pub(crate) async fn read<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<AdmittedTurn>, HostError> {
    get_kv(host, NS_SESS, &format!("last_binding/{session_id}")).await
}

pub(crate) async fn externally_driven<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    active: Option<&ActiveTurn>,
) -> Result<bool, HostError> {
    let Some(active) = active else {
        return Ok(false);
    };
    Ok(read(host, session_id).await?.is_some_and(|turn| {
        turn.room_turn_id == active.turn_id && turn.binding.runtime.is_some()
    }))
}

pub(crate) async fn save<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn: &AdmittedTurn,
) -> Result<(), HostError> {
    put_kv(host, NS_SESS, &format!("last_binding/{session_id}"), turn).await
}

pub(crate) async fn native<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    provider: &AccountProvider,
) -> Result<SessionBindingRes, HostError> {
    let req = SessionBindingReq {
        session_id: session_id.to_owned(),
    };
    call_json(host, &provider.service, SESSION_BINDING, &req).await
}

pub(crate) async fn finish<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_turn_id: &str,
) -> Result<Option<Delivery>, HostError> {
    let Some(mut turn) = read(host, session_id)
        .await?
        .filter(|turn| turn.room_turn_id == room_turn_id)
    else {
        return Ok(None);
    };
    if turn.delivery != Delivery::Pending {
        return Ok(Some(turn.delivery));
    }
    turn.delivery = if turn.binding.runtime.is_some() {
        let providers = crate::handoff_admission::providers(host).await?;
        let provider = crate::handoff_admission::provider(&providers, &turn.binding.provider)?;
        let facts = native(host, session_id, provider).await?;
        match facts
            .last_prompt
            .filter(|prompt| prompt.turn_id == turn.loop_turn_id)
        {
            Some(prompt) => match (prompt.outcome, prompt.refusal_reason) {
                (PromptOutcome::Accepted, _) => Delivery::Inline,
                (
                    PromptOutcome::RefusedBeforePrompt,
                    Some(
                        PromptRefusalReason::NativeSessionLost
                        | PromptRefusalReason::ModelSwitchUnsupported,
                    ),
                ) => Delivery::NativeRefused,
                (PromptOutcome::RefusedBeforePrompt | PromptOutcome::PromptDropped, _) => {
                    Delivery::Unsent
                }
                (PromptOutcome::Uncertain, _) => Delivery::Pending,
            },
            None => Delivery::Pending,
        }
    } else if checkpoint(host, session_id)
        .await?
        .is_some_and(|cp| turn.checkpoint_matches(&cp) && cp.step > 0)
    {
        Delivery::Inline
    } else {
        Delivery::Pending
    };
    if turn.delivery != Delivery::Pending {
        save(host, session_id, &turn).await?;
    }
    Ok(Some(turn.delivery))
}

pub(crate) async fn may_have_dispatched<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_turn_id: &str,
) -> Result<bool, HostError> {
    let Some(turn) = read(host, session_id)
        .await?
        .filter(|turn| turn.room_turn_id == room_turn_id)
    else {
        return Ok(false);
    };
    Ok(checkpoint(host, session_id)
        .await?
        .is_some_and(|cp| cp.turn_id >= turn.loop_turn_id))
}
