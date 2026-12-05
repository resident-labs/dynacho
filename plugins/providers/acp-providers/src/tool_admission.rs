use dyna_accounts_contracts::ProviderCapability;
use dyna_session_contracts::{AcpToolAdmission, AcpToolSelection, TOPIC_ACP_TOOL_ADMISSION};
use nacho_contracts::agent::ExternalTurnReq;

use crate::host::{Host, HostError, decode, encode};
use crate::turn::{AgentCliState, vendor_for};

pub(crate) async fn direct_tool<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: &ExternalTurnReq,
) -> Result<Option<String>, HostError> {
    if !state.require_rooms_admission {
        return Ok(None);
    }
    let config = &req.model_config;
    let vendor = vendor_for(state, config.provider.trim())?;
    if !vendor
        .provider()
        .capabilities
        .contains(&ProviderCapability::CliCodemodeOnly)
    {
        return Ok(None);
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
        AcpToolSelection::Unmanaged => Ok(None),
        AcpToolSelection::Admitted { direct_tool } => Ok(direct_tool),
        AcpToolSelection::Unresolved => Err(HostError::new(
            "acp_admission_unanswered",
            "Rooms did not verify the CLI tool selection for this turn.",
        )),
    }
}
