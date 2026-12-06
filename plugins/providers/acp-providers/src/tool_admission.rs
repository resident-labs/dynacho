use dyna_accounts_contracts::ProviderCapability;
use dyna_session_contracts::{AcpToolAdmission, AcpToolSelection, TOPIC_ACP_TOOL_ADMISSION};
use nacho_contracts::agent::ExternalTurnReq;
use nacho_contracts::compute::{
    ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeTier,
};
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::turn::{AgentCliState, vendor_for};

pub(crate) enum TurnAdmission<'a> {
    Unmanaged(Option<&'a str>),
    Managed {
        account_id: &'a str,
        direct_tool: Option<String>,
    },
}

pub(crate) async fn resolve<'a, H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: &'a ExternalTurnReq,
) -> Result<TurnAdmission<'a>, HostError> {
    let config = &req.model_config;
    let unmanaged = TurnAdmission::Unmanaged(config.account_id.as_deref());
    if !state.require_rooms_admission {
        return Ok(unmanaged);
    }
    let vendor = vendor_for(state, config.provider.trim())?;
    if !vendor
        .provider()
        .capabilities
        .contains(&ProviderCapability::CliCodemodeOnly)
    {
        return Ok(unmanaged);
    }
    let read = AcpToolAdmission {
        session_id: req.session_id.clone(),
        loop_turn_id: req.turn_id,
        route_provider: config.provider.clone(),
        route_model: config.model.clone(),
        account_id: config.account_id.clone(),
        selection: AcpToolSelection::Unresolved,
    };
    let mut response: AcpToolAdmission =
        decode(host.emit(TOPIC_ACP_TOOL_ADMISSION, encode(&read)?).await?)?;
    let selection = std::mem::replace(&mut response.selection, AcpToolSelection::Unresolved);
    if response != read {
        return Err(HostError::new(
            "acp_admission_mismatch",
            "The CLI tool selection was not returned for this turn.",
        ));
    }
    match selection {
        AcpToolSelection::Unmanaged => Ok(unmanaged),
        AcpToolSelection::Admitted { direct_tool } => {
            let account_id = config.account_id.as_deref().ok_or_else(|| {
                HostError::new(
                    "acp_admission_mismatch",
                    "The admitted CLI turn has no account.",
                )
            })?;
            if direct_tool.is_some() {
                require_compute_ready(host, &req.session_id).await?;
            }
            Ok(TurnAdmission::Managed {
                account_id,
                direct_tool,
            })
        }
        AcpToolSelection::Unresolved => Err(HostError::new(
            "acp_admission_unanswered",
            "Rooms did not verify the CLI tool selection for this turn.",
        )),
    }
}

async fn require_compute_ready<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let req = ComputeEnsureReq {
        session_id: session_id.to_owned(),
        min_tier: Some(ComputeTier::Container),
        required_capabilities: vec![ComputeCapability::CodeExec],
    };
    let ensured: ComputeEnsureRes = call_json(host, services::COMPUTE, "ensure", &req)
        .await
        .map_err(|_| boxed_tools_need_box())?;
    let provider = ensured.provider_id.trim();
    let has_code_exec = ensured.capabilities.is_empty()
        || ensured.capabilities.contains(&ComputeCapability::CodeExec);
    if provider.is_empty()
        || provider.eq_ignore_ascii_case("local")
        || ensured.tier != ComputeTier::Container
        || !has_code_exec
    {
        return Err(boxed_tools_need_box());
    }
    Ok(())
}

fn boxed_tools_need_box() -> HostError {
    HostError::new(
        "boxed_tools_need_box",
        "The selected CLI tools require a ready Linux session box, not host fallback or an isolate.",
    )
}
