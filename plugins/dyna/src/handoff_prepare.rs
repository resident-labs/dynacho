use dyna_accounts_contracts::{
    AccountProvider, CHECK_NARROW_READY, CheckNarrowReadyReq, SessionBindingRes,
};
use dyna_session_contracts::{
    ApiProfileBinding, CodemodeAdmission, METHOD_STAGE_API_TURN, PROFILES_SERVICE, StageApiTurnReq,
    StageApiTurnRes, TOPIC_CODEMODE_ADMISSION,
};
use nacho_contracts::agent::{LoopCheckpoint, RunTurnReq};
use nacho_contracts::providers::non_default_account_id;

use crate::account_switch::{self, Continuation};
use crate::handoff_admission::{self, AccountRequest};
use crate::handoff_log;
use crate::handoff_state::{self, AdmittedTurn, BoundModel, Delivery};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::profile::TurnModel;
use crate::{handoff_boundary, handoff_context, handoff_transition};

pub(crate) async fn prepare<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    room_turn_id: &str,
    profile: TurnModel,
    request: &mut RunTurnReq,
) -> Result<usize, HostError> {
    let cutoff = handoff_boundary::ensure(host, session_id).await?;
    let previous = handoff_state::read(host, session_id).await?;
    let managed = profile.api_binding.is_some() || profile.runtime_id.is_some();
    if previous.is_none() && !managed {
        return Ok(0);
    }
    let providers = handoff_admission::providers(host).await?;
    let checkpoint = handoff_admission::checkpoint(host, session_id).await?;
    let source = outgoing(&providers, previous.as_ref(), checkpoint.as_ref(), &profile)?;
    let native = match source {
        Some(source) => handoff_state::native(host, session_id, source).await?,
        None => SessionBindingRes::default(),
    };
    let target = resolve_target(
        host,
        &providers,
        (previous.as_ref(), checkpoint.as_ref(), &native),
        &profile,
        (session_id, room_turn_id, request),
    )
    .await?;
    let acp_direct_tool =
        crate::acp_admission::select(host, session_id, profile.acp_codemode_only).await?;
    check_acp_narrow_ready(host, &providers, &target.provider, acp_direct_tool.is_some()).await?;
    let native_direct_tool = select_native_direct_tool(
        host,
        session_id,
        profile.api_binding.as_ref().is_some_and(|b| b.codemode_only),
    )
    .await?;
    let prefix_bytes = prepare_handoff(
        host,
        request,
        (previous.as_ref(), checkpoint.as_ref(), source, &native),
        (&target, acp_direct_tool.as_deref()),
        cutoff,
    )
    .await?;
    let proposed = checkpoint.as_ref().map_or(1, |cp| cp.turn_id.saturating_add(1));
    stage(host, request, room_turn_id, (profile.api_binding, native_direct_tool), &target).await?;
    let turn = AdmittedTurn {
        binding: target,
        room_turn_id: room_turn_id.to_owned(),
        loop_turn_id: proposed,
        route_provider: request.model_config.provider.clone(),
        route_model: request.model_config.model.clone(),
        acp_direct_tool,
        delivery: Delivery::Pending,
        had_prefix: prefix_bytes > 0,
    };
    handoff_state::save(host, session_id, &turn).await?;
    Ok(prefix_bytes)
}

async fn resolve_target<H: Host + ?Sized>(
    host: &H,
    providers: &[AccountProvider],
    state: (
        Option<&AdmittedTurn>,
        Option<&LoopCheckpoint>,
        &SessionBindingRes,
    ),
    profile: &TurnModel,
    (session_id, room_turn_id, request): (&str, &str, &RunTurnReq),
) -> Result<BoundModel, HostError> {
    if profile.api_binding.is_some() || profile.runtime_id.is_some() {
        return admit(host, providers, state, profile, (session_id, room_turn_id)).await;
    }
    Ok(BoundModel {
        provider: request.model_config.provider.clone(),
        model: request.model_config.model.clone(),
        account: request.model_config.account_id.clone().unwrap_or_default(),
        reasoning: request.model_config.reasoning_effort,
        runtime: None,
    })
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
    (previous, checkpoint, native): (
        Option<&AdmittedTurn>,
        Option<&LoopCheckpoint>,
        &SessionBindingRes,
    ),
    profile: &TurnModel,
    (session_id, room_turn_id): (&str, &str),
) -> Result<BoundModel, HostError> {
    let config = &profile.model_config;
    let api = profile.api_binding.as_ref();
    let id = api.map_or(config.provider.as_str(), |b| &b.provider_id);
    let model = api.map_or(config.model.as_str(), |b| &b.model);
    let provider = handoff_admission::provider(providers, id)?;
    let previous_account = native
        .owner
        .as_ref()
        .filter(|owner| owner.provider_id == id)
        .map(|owner| owner.account_id.as_str())
        .or_else(|| {
            previous
                .filter(|turn| turn.binding.provider == id)
                .map(|turn| turn.binding.account.as_str())
        })
        .or_else(|| {
            checkpoint
                .filter(|cp| cp.model_config.provider == id)
                .and_then(|cp| cp.model_config.account_id.as_deref())
        });
    let previous_account = non_default_account_id(previous_account);
    let continuation = account_switch::source(host, session_id).await?;
    let (from_account, recovered_account) = match continuation.as_ref() {
        Some(Continuation::AccountChange { provider, from }) if provider == id => {
            (Some(from.as_str()), None)
        }
        Some(Continuation::NativeRecovery { provider, account }) if provider == id => {
            (None, Some(account.as_str()))
        }
        _ => (None, None),
    };
    let account = handoff_admission::account(
        host,
        AccountRequest {
            session_id,
            room_turn_id,
            provider,
            model,
            explicit: config.account_id.as_deref().or(recovered_account),
            previous_account: previous_account.as_deref(),
            continuing: previous.map_or(checkpoint.is_some(), |turn| turn.binding.provider == id),
            from_account,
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

async fn prepare_handoff<H: Host + ?Sized>(
    host: &H,
    request: &mut RunTurnReq,
    (previous, checkpoint, outgoing, native): (
        Option<&AdmittedTurn>,
        Option<&LoopCheckpoint>,
        Option<&AccountProvider>,
        &SessionBindingRes,
    ),
    (target, direct_tool): (&BoundModel, Option<&str>),
    cutoff: u64,
) -> Result<usize, HostError> {
    let Some(reason) =
        handoff_transition::fresh_reason(previous, checkpoint, native, target, direct_tool)
    else {
        return Ok(0);
    };
    let inline = handoff_context::select(host, request, cutoff, Some(reason)).await?;
    if checkpoint.is_some() || native.owner.is_some() || native.in_flight {
        handoff_transition::reset(host, &request.session_id, outgoing, native).await?;
    }
    let Some(inline) = inline else {
        return Ok(0);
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
    Ok(inline.prefix_bytes)
}

async fn check_acp_narrow_ready<H: Host + ?Sized>(
    host: &H,
    providers: &[AccountProvider],
    provider_id: &str,
    narrow: bool,
) -> Result<(), HostError> {
    if !narrow {
        return Ok(());
    }
    let provider = handoff_admission::provider(providers, provider_id)?;
    let req = CheckNarrowReadyReq {
        provider_id: provider.id.clone(),
    };
    let _: serde_json::Value =
        call_json(host, &provider.service, CHECK_NARROW_READY, &req).await?;
    Ok(())
}

async fn select_native_direct_tool<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    requested: bool,
) -> Result<Option<String>, HostError> {
    if !requested {
        return Ok(None);
    }
    let admission = CodemodeAdmission {
        session_id: session_id.to_owned(),
        direct_tool: None,
    };
    let result = host
        .emit_intercept(TOPIC_CODEMODE_ADMISSION, encode(&admission)?)
        .await?;
    let declared = decode::<CodemodeAdmission>(result)?;
    declared.validated_tool(session_id).map(Some).ok_or_else(|| {
        HostError::new(
            "codemode_unavailable",
            "This profile requires codemode-only mode, but no working boxed tool bridge is available for this session.",
        )
    })
}

async fn stage<H: Host + ?Sized>(
    host: &H,
    request: &mut RunTurnReq,
    room_turn_id: &str,
    (api, direct_tool): (Option<ApiProfileBinding>, Option<String>),
    target: &BoundModel,
) -> Result<(), HostError> {
    if let Some(binding) = api {
        let req = StageApiTurnReq {
            session_id: request.session_id.clone(),
            turn_id: room_turn_id.to_owned(),
            binding,
            account_id: target.account.clone(),
            direct_tool,
        };
        let res: StageApiTurnRes =
            call_json(host, PROFILES_SERVICE, METHOD_STAGE_API_TURN, &req).await?;
        request.model_config = res.model_config;
    } else if !target.account.is_empty() {
        request.model_config.account_id = Some(target.account.clone());
    }
    Ok(())
}
