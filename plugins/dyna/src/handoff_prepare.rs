use dyna_accounts_contracts::{AccountProvider, SessionBindingRes};
use dyna_session_contracts::{
    ApiProfileBinding, METHOD_STAGE_API_TURN, PROFILES_SERVICE, StageApiTurnReq, StageApiTurnRes,
};
use nacho_contracts::agent::{LoopCheckpoint, RunTurnReq};
use nacho_contracts::providers::non_default_account_id;

use crate::account_switch;
use crate::handoff_admission::{self, AccountRequest};
use crate::handoff_log;
use crate::handoff_state::{self, AdmittedTurn, BoundModel, Delivery};
use crate::host::{Host, HostError, call_json};
use crate::profile::TurnModel;
use crate::{handoff_context, handoff_transition};

pub(crate) async fn prepare<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_turn_id: &str,
    profile: TurnModel,
    request: &mut RunTurnReq,
) -> Result<(), HostError> {
    let previous = handoff_state::read(host, session_id).await?;
    let managed = profile.api_binding.is_some() || profile.runtime_id.is_some();
    if previous.is_none() && !managed {
        return Ok(());
    }
    let providers = handoff_admission::providers(host).await?;
    let checkpoint = handoff_admission::checkpoint(host, session_id).await?;
    let source = outgoing(&providers, previous.as_ref(), checkpoint.as_ref(), &profile)?;
    let native = if let Some(source) = source {
        handoff_state::native(host, session_id, source).await?
    } else {
        SessionBindingRes::default()
    };
    let target = if managed {
        admit(
            host,
            &providers,
            previous.as_ref(),
            checkpoint.as_ref(),
            &profile,
            request,
        )
        .await?
    } else {
        BoundModel {
            provider: request.model_config.provider.clone(),
            model: request.model_config.model.clone(),
            account: request.model_config.account_id.clone().unwrap_or_default(),
            reasoning: request.model_config.reasoning_effort,
            runtime: None,
        }
    };
    let fresh =
        handoff_transition::needs_fresh(previous.as_ref(), checkpoint.as_ref(), &native, &target);
    let had_prefix = if fresh {
        prepare_fresh(host, request, checkpoint.as_ref(), source, &native).await?
    } else {
        false
    };
    let proposed = checkpoint
        .as_ref()
        .map_or(1, |cp| cp.turn_id.saturating_add(1));
    stage(host, request, room_turn_id, profile.api_binding, &target).await?;
    let turn = AdmittedTurn {
        binding: target,
        room_turn_id: room_turn_id.to_owned(),
        loop_turn_id: proposed,
        route_provider: request.model_config.provider.clone(),
        route_model: request.model_config.model.clone(),
        delivery: Delivery::Pending,
        had_prefix,
    };
    handoff_state::save(host, session_id, &turn).await
}

fn outgoing<'a>(
    providers: &'a [AccountProvider],
    previous: Option<&AdmittedTurn>,
    checkpoint: Option<&LoopCheckpoint>,
    target: &TurnModel,
) -> Result<Option<&'a AccountProvider>, HostError> {
    if let Some(previous) = previous.filter(|turn| turn.binding.runtime.is_some()) {
        return handoff_admission::provider(providers, &previous.binding.provider).map(Some);
    }
    if let Some(provider) = checkpoint.and_then(|cp| {
        providers
            .iter()
            .find(|p| p.runtime_id.is_some() && p.id == cp.model_config.provider)
    }) {
        return Ok(Some(provider));
    }
    if target.runtime_id.is_some() {
        return handoff_admission::provider(providers, &target.model_config.provider).map(Some);
    }
    Ok(None)
}

async fn admit<H: Host + ?Sized>(
    host: &H,
    providers: &[AccountProvider],
    previous: Option<&AdmittedTurn>,
    checkpoint: Option<&LoopCheckpoint>,
    profile: &TurnModel,
    request: &RunTurnReq,
) -> Result<BoundModel, HostError> {
    let config = &request.model_config;
    let api = profile.api_binding.as_ref();
    let id = api.map_or(config.provider.as_str(), |b| &b.provider_id);
    let model = api.map_or(config.model.as_str(), |b| &b.model);
    let provider = handoff_admission::provider(providers, id)?;
    let previous_account = previous
        .filter(|turn| turn.binding.provider == id)
        .and_then(|turn| non_default_account_id(Some(&turn.binding.account)))
        .or_else(|| {
            checkpoint
                .filter(|cp| cp.model_config.provider == id)
                .and_then(|cp| non_default_account_id(cp.model_config.account_id.as_deref()))
        });
    let from = account_switch::source(host, &request.session_id).await?;
    let account = handoff_admission::account(
        host,
        AccountRequest {
            session_id: &request.session_id,
            provider,
            model,
            explicit: config.account_id.as_deref(),
            previous_account: previous_account.as_deref(),
            continuing: previous.map_or(checkpoint.is_some(), |turn| turn.binding.provider == id),
            from_account: from
                .as_ref()
                .filter(|source| source.provider_id == id)
                .map(|source| source.from_account_id.as_str()),
        },
    )
    .await?;
    Ok(BoundModel {
        provider: id.to_owned(),
        model: model.to_owned(),
        account,
        reasoning: api.map_or(config.reasoning_effort, |b| b.reasoning_effort),
        runtime: profile.runtime_id.clone(),
    })
}

async fn prepare_fresh<H: Host + ?Sized>(
    host: &H,
    request: &mut RunTurnReq,
    checkpoint: Option<&LoopCheckpoint>,
    outgoing: Option<&AccountProvider>,
    native: &SessionBindingRes,
) -> Result<bool, HostError> {
    let inline = handoff_context::select(host, request, 0).await?;
    if checkpoint.is_some() || native.owner.is_some() || native.in_flight {
        handoff_transition::reset(host, &request.session_id, outgoing, native).await?;
    }
    let Some(inline) = inline else {
        return Ok(false);
    };
    handoff_log::prepare(
        host,
        &request.session_id,
        inline.tail_seq,
        inline.prefix_bytes,
        &inline.prompt,
    )
    .await?;
    request.prompt = inline.prompt;
    Ok(true)
}

async fn stage<H: Host + ?Sized>(
    host: &H,
    request: &mut RunTurnReq,
    room_turn_id: &str,
    api: Option<ApiProfileBinding>,
    target: &BoundModel,
) -> Result<(), HostError> {
    if let Some(binding) = api {
        let req = StageApiTurnReq {
            session_id: request.session_id.clone(),
            turn_id: room_turn_id.to_owned(),
            binding,
            account_id: target.account.clone(),
        };
        let res: StageApiTurnRes =
            call_json(host, PROFILES_SERVICE, METHOD_STAGE_API_TURN, &req).await?;
        request.model_config = res.model_config;
    } else if !target.account.is_empty() {
        request.model_config.account_id = Some(target.account.clone());
    }
    Ok(())
}
