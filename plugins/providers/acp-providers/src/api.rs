use std::path::Path;

use dyna_accounts_contracts::{
    ACCOUNT_DELETE_CREDENTIALS, DeleteAccountCredentialsReq, LIST_MODELS, REGISTER_PROVIDER,
    RESET_ACCOUNT_CONVERSATION, RegisterProviderReq, ReservedAccountId,
    ResetAccountConversationReq, SESSION_BINDING, SIGNIN_CANCEL, SIGNIN_FINISH, SIGNIN_PENDING,
    SIGNIN_START, SignInCancelReq, SignInFinishReq, SignInFinishRes, SignInPendingRes,
    SignInStartReq, UNREGISTER_PLUGIN, UnregisterPluginReq, validate_account_write_id,
};
use nacho_contracts::runtime::UnregisterRuntimeReq;
use serde_json::{Value, json};

use crate::accounts;
use crate::boxed_mcp;
use crate::external_turn;
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ACCOUNTS_SERVICE, ID, RUNTIME_ID, RUNTIMES_SERVICE, SERVICE};
use crate::sandbox;
use crate::turn::{self, AgentCliState};
use crate::usage_sync;

pub(crate) async fn register_services<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
) -> Result<(), HostError> {
    call_void(
        host,
        RUNTIMES_SERVICE,
        "unregister",
        &UnregisterRuntimeReq { id: RUNTIME_ID.to_owned() },
    )
    .await?;
    let mut providers: Vec<_> = state.vendors.values().map(|v| v.provider()).collect();
    providers.sort_by(|a, b| a.id.cmp(&b.id));
    for provider in providers {
        let req = RegisterProviderReq {
            plugin_id: ID.to_owned(),
            provider,
        };
        let _ = call_void(host, ACCOUNTS_SERVICE, REGISTER_PROVIDER, &req).await;
    }
    accounts::reconcile_missing_credentials(host, &state.vendors, &state.data_dir).await;
    usage_sync::sync_all_accounts(state, host).await;
    Ok(())
}

pub(crate) async fn unregister_services<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
) {
    state.supervisor.stop_all().await;
    let _ = call_void(
        host,
        ACCOUNTS_SERVICE,
        UNREGISTER_PLUGIN,
        &UnregisterPluginReq {
            plugin_id: ID.to_owned(),
        },
    )
    .await;
}

pub async fn on_event<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    topic: &str,
    payload: Value,
) {
    if topic == nacho_contracts::topics::AGENT_CANCEL_REQUESTED {
        if let Ok(req) = decode(payload) {
            let _ = external_turn::cancel_external_turn(state, host, req).await;
        }
        return;
    }
    if topic == crate::manifest::TOPIC_USAGE_REFRESH_REQUESTED {
        let source_id = payload
            .get("source_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        usage_sync::handle_refresh_requested(state, host, source_id.as_deref()).await;
    }
}

pub async fn dispatch<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        boxed_mcp::AVAILABLE => encode(&state.boxed_mcp_base_url.is_some()),
        boxed_mcp::TOOL_EXCLUSIONS => {
            #[derive(serde::Deserialize)]
            struct SessionReq {
                session_id: String,
            }
            let SessionReq { session_id } = decode(input)?;
            encode(&state.mcp_registry.boxed_tool_exclusions(&session_id))
        }
        boxed_mcp::ISSUE => {
            let base_url = state.boxed_mcp_base_url.as_deref().ok_or_else(|| {
                HostError::new("boxed_mcp_unavailable", "boxed MCP is not configured")
            })?;
            encode(&state.mcp_registry.issue_boxed(base_url, decode(input)?)?)
        }
        boxed_mcp::REVOKE => {
            state.mcp_registry.boxed.revoke(&decode(input)?);
            Ok(Value::Null)
        }
        "run_external_turn" => {
            encode(&external_turn::run_external_turn(state, host, decode(input)?).await?)
        }
        "resume" => encode(&turn::resume(state, host, decode(input)?).await?),
        "steer" => encode(&turn::steer(state, host, decode(input)?).await?),
        "cancel_turn" => {
            turn::cancel_turn(state, host, decode(input)?).await?;
            Ok(Value::Null)
        }
        "turn_status" => encode(&turn::turn_status(state, decode(input)?)),
        "clear" => encode(&turn::clear(state, host, decode(input)?).await?),
        SESSION_BINDING => {
            encode(&crate::session_binding::read(&state.supervisor, host, decode(input)?).await?)
        }
        RESET_ACCOUNT_CONVERSATION => {
            let req: ResetAccountConversationReq = decode(input)?;
            turn::vendor_for(state, &req.provider_id)?;
            state
                .supervisor
                .reset_account_conversation(host, req, &state.mcp_registry)
                .await?;
            Ok(Value::Null)
        }
        "compute_status" | "sleep_compute" | "pull_changes" | "remote_git_status"
        | "remote_git_diff" => sandbox::forward_compute(host, method, input).await,
        _ => dispatch_accounts(state, host, method, input).await,
    }
}

async fn dispatch_accounts<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        LIST_MODELS => encode(&accounts::list_models(
            &state.vendors,
            &state.data_dir,
            &decode(input)?,
        )?),
        SIGNIN_START => signin_start(state, host, decode(input)?).await,
        SIGNIN_FINISH => signin_finish(state, host, decode(input)?).await,
        SIGNIN_CANCEL => signin_cancel(state, host, decode(input)?).await,
        SIGNIN_PENDING => {
            let pending = state.vendors.values().find_map(|v| v.pending_signin());
            encode(&SignInPendingRes { pending })
        }
        ACCOUNT_DELETE_CREDENTIALS => {
            let req: DeleteAccountCredentialsReq = decode(input)?;
            turn::vendor_for(state, &req.provider_id)?;
            let account = Path::new(&req.account_id);
            if account.file_name() != Some(account.as_os_str()) {
                return Err(HostError::new(
                    "invalid_account_id",
                    "Account ID must be a single directory name.",
                ));
            }
            let _ = std::fs::remove_dir_all(state.account_dir(&req.provider_id, &req.account_id));
            usage_sync::remove_account(host, &req.provider_id, &req.account_id).await;
            Ok(json!({ "ok": true }))
        }
        other => Err(HostError::new(
            "unknown_method",
            format!("unknown method {SERVICE}.{other}"),
        )),
    }
}

async fn signin_start<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: SignInStartReq,
) -> Result<Value, HostError> {
    let vendor = state.vendors.get(&req.provider_id).ok_or_else(|| {
        HostError::new(
            "unknown_provider",
            format!("unknown provider '{}'", req.provider_id),
        )
    })?;
    if let Some(account_id) = req.reconnect_account_id.as_deref() {
        validate_account_write_id(account_id).map_err(|err| {
            HostError::new(
                ReservedAccountId::CODE,
                format!("{err} Sign in as a new account."),
            )
        })?;
    }
    let pending = vendor
        .signin_start(
            &state.data_dir,
            &req,
            state.process_runtime(),
            state.ui_notifier(),
        )
        .await?;
    let _ = host
        .emit(
            crate::manifest::TOPIC_UI_UPDATED,
            json!({ "reason": "signin_started" }),
        )
        .await;
    encode(&pending)
}

async fn signin_finish<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: SignInFinishReq,
) -> Result<Value, HostError> {
    let vendor = state
        .vendors
        .values()
        .find(|v| {
            v.pending_signin()
                .is_some_and(|p| p.attempt_id == req.attempt_id)
        })
        .ok_or_else(|| HostError::new("no_attempt", "no sign-in attempt matches that id"))?;
    let completed = vendor.signin_finish(&state.data_dir, &req).await?;
    accounts::record_signin_completed(host, &completed, vendor.default_label_prefix()).await?;
    usage_sync::sync_account(
        state,
        host,
        &completed.provider_id,
        &completed.account_id,
    )
    .await;
    encode(&SignInFinishRes {
        account_id: completed.account_id,
    })
}

async fn signin_cancel<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: SignInCancelReq,
) -> Result<Value, HostError> {
    for vendor in state.vendors.values() {
        if vendor
            .pending_signin()
            .is_some_and(|p| p.attempt_id == req.attempt_id)
        {
            vendor.signin_cancel(&req).await?;
            let _ = host
                .emit(
                    crate::manifest::TOPIC_UI_UPDATED,
                    json!({ "reason": "signin_cancelled" }),
                )
                .await;
            return Ok(json!({ "ok": true }));
        }
    }
    Ok(json!({ "ok": true }))
}
