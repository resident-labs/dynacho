use dyna_session_contracts::{
    ApiProfileBinding, CodemodeAdmission, StageApiTurnReq, StageApiTurnRes,
    TOPIC_CODEMODE_ADMISSION, VerifyStagedTurnReq,
};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig};
use nacho_contracts::providers::non_default_account_id;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::{route, store};

const ALIAS_PREFIX: &str = "turn:";

#[derive(Serialize, Deserialize)]
pub(crate) struct StagedApiTurn {
    alias: String,
    binding: ApiProfileBinding,
    account_id: String,
    target_service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct_tool: Option<String>,
}

impl StagedApiTurn {
    pub(crate) fn concrete_config(&self) -> ModelConfig {
        ModelConfig {
            provider: self.binding.provider_id.clone(),
            model: self.binding.model.clone(),
            base_url: None,
            api_key: None,
            account_id: Some(self.account_id.clone()),
            max_tokens: None,
            reasoning_effort: self.binding.reasoning_effort,
        }
    }
}

pub(crate) fn is_alias(model: &str) -> bool {
    model.trim().starts_with(ALIAS_PREFIX)
}

pub(crate) async fn stage<H: Host + ?Sized>(
    host: &H,
    req: StageApiTurnReq,
) -> Result<StageApiTurnRes, HostError> {
    if req.session_id.trim().is_empty()
        || req.session_id.contains(':')
        || req.turn_id.trim().is_empty()
        || req.binding.model.trim().is_empty()
    {
        return Err(HostError::new(
            "invalid_staged_turn",
            "staging an API turn requires a session, turn ID and concrete model",
        ));
    }
    let account_id = non_default_account_id(Some(&req.account_id)).ok_or_else(|| {
        HostError::new(
            "missing_pinned_account",
            "staging an API turn requires an admitted account ID",
        )
    })?;
    let alias = format!("{ALIAS_PREFIX}{}:{}", req.session_id, req.turn_id);
    let direct_tool = resolve_direct_tool(
        host,
        &req.session_id,
        req.binding.codemode_only,
        req.direct_tool,
    )
    .await?;
    let turn = StagedApiTurn {
        alias,
        direct_tool,
        target_service: route::completion_service(host, &req.binding.provider_id).await?,
        binding: req.binding,
        account_id,
    };
    store::put_staged_turn(host, &req.session_id, &turn).await?;
    let model_config = ModelConfig {
        provider: SERVICE.to_owned(),
        model: turn.alias.clone(),
        ..turn.concrete_config()
    };
    Ok(StageApiTurnRes { model_config })
}

async fn resolve_direct_tool<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    codemode_only: bool,
    carried: Option<String>,
) -> Result<Option<String>, HostError> {
    if !codemode_only {
        if carried.is_some() {
            return Err(HostError::new(
                "invalid_staged_turn",
                "an ordinary API turn cannot stage a codemode direct tool",
            ));
        }
        return Ok(None);
    }
    if let Some(tool) = carried {
        let tool = tool.trim();
        if tool.is_empty() {
            return Err(HostError::new(
                "invalid_staged_turn",
                "staging a codemode-only API turn requires a non-empty direct tool",
            ));
        }
        return Ok(Some(tool.to_owned()));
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

fn ensure_direct_tool_valid(turn: &StagedApiTurn) -> Result<(), HostError> {
    if turn.binding.codemode_only
        && turn
            .direct_tool
            .as_deref()
            .is_none_or(|tool| tool.trim().is_empty())
    {
        return Err(HostError::new(
            "codemode_unavailable",
            "The staged codemode-only turn has no admitted direct tool.",
        ));
    }
    Ok(())
}

pub(crate) async fn verify<H: Host + ?Sized>(
    host: &H,
    req: VerifyStagedTurnReq,
) -> Result<(), HostError> {
    let Some(turn) = store::get_staged_turn(host, &req.session_id).await? else {
        return Ok(());
    };
    ensure_direct_tool_valid(&turn)
}

pub(crate) async fn load<H: Host + ?Sized>(
    host: &H,
    stream_session_id: Option<&str>,
    config: &ModelConfig,
) -> Result<StagedApiTurn, HostError> {
    let missing = || HostError::new("staged_turn_not_found", "no matching staged API turn");
    let (session_id, _) = config
        .model
        .strip_prefix(ALIAS_PREFIX)
        .and_then(|alias| alias.split_once(':'))
        .ok_or_else(missing)?;
    if stream_session_id.is_some_and(|stream_session| stream_session != session_id) {
        return Err(missing());
    }
    let turn = store::get_staged_turn(host, session_id)
        .await?
        .filter(|turn| config.model == turn.alias)
        .ok_or_else(missing)?;
    if config.provider != SERVICE || config.account_id.as_deref() != Some(turn.account_id.as_str())
    {
        return Err(HostError::new(
            "staged_turn_mismatch",
            "completion does not match the staged API turn provider and account",
        ));
    }
    ensure_direct_tool_valid(&turn)?;
    Ok(turn)
}

pub(crate) async fn complete<H: Host + ?Sized>(
    host: &H,
    req: CompleteReq,
) -> Result<CompleteRes, HostError> {
    let turn = load(host, req.stream_session_id.as_deref(), &req.config).await?;
    let config = ModelConfig {
        max_tokens: req.config.max_tokens,
        ..turn.concrete_config()
    };
    route::forward_complete(
        host,
        &turn.target_service,
        CompleteReq { config, ..req },
        turn.direct_tool.as_deref(),
    )
    .await
}
