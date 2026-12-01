use dyna_accounts_contracts::{
    ACCOUNT_CLEAR_LIMIT, ACCOUNT_REMOVE, ACCOUNT_SET_PREFERRED, ACCOUNTS_SNAPSHOT, LIST_MODELS,
    REGISTER_ACCOUNT_SOURCE, RegisterAccountSourceReq, SIGNIN_CANCEL, SIGNIN_FINISH, SIGNIN_START,
    SignInCancelReq, SignInFinishReq, SignInFinishRes, SignInStartReq, UNREGISTER_ACCOUNT_SOURCE,
    UnregisterAccountSourceReq,
};
use nacho_contracts::runtime::{
    RegisterRuntimeReq, RuntimeReadiness, RuntimeTarget, UnregisterRuntimeReq,
};
use serde_json::{Value, json};

use crate::accounts;
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{
    ID, PODMAN_SERVICE, POOL_SERVICE, RUNTIME_ID, RUNTIMES_SERVICE, SERVICE,
};
use crate::turn::{self, AgentCliState};

pub(crate) async fn register_services<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let target = RuntimeTarget {
        id: RUNTIME_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Agent CLI".to_owned(),
        icon: "terminal".to_owned(),
        description: "Runs vendor agent CLIs over ACP with Dyna MCP tools".to_owned(),
        priority: 40,
        readiness: RuntimeReadiness::Ready,
        status_detail: None,
        connect_action: None,
        connect_label: None,
        disconnect_action: None,
        deploy_plan: None,
        inventory: None,
    };
    call_void(
        host,
        RUNTIMES_SERVICE,
        "register",
        &RegisterRuntimeReq { target },
    )
    .await?;
    let _ = call_void(
        host,
        POOL_SERVICE,
        REGISTER_ACCOUNT_SOURCE,
        &RegisterAccountSourceReq {
            service: SERVICE.to_owned(),
        },
    )
    .await;
    Ok(())
}

pub(crate) async fn unregister_services<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
) {
    state.supervisor.stop_all().await;
    let _ = call_void(
        host,
        RUNTIMES_SERVICE,
        "unregister",
        &UnregisterRuntimeReq {
            id: RUNTIME_ID.to_owned(),
        },
    )
    .await;
    let _ = call_void(
        host,
        POOL_SERVICE,
        UNREGISTER_ACCOUNT_SOURCE,
        &UnregisterAccountSourceReq {
            service: SERVICE.to_owned(),
        },
    )
    .await;
}

pub async fn dispatch<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "run_turn" => encode(&turn::run_turn(state, host, decode(input)?).await?),
        "resume" => encode(&turn::resume(state, host, decode(input)?).await?),
        "steer" => encode(&turn::steer(state, host, decode(input)?).await?),
        "cancel_turn" => {
            turn::cancel_turn(state, host, decode(input)?).await?;
            Ok(Value::Null)
        }
        "turn_status" => encode(&turn::turn_status(state, decode(input)?)),
        "clear" => encode(&turn::clear(state, host, decode(input)?).await?),
        "compute_status"
        | "sleep_compute"
        | "pull_changes"
        | "remote_git_status"
        | "remote_git_diff" => host.call(PODMAN_SERVICE, method, input).await,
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
        ACCOUNTS_SNAPSHOT => encode(
            &accounts::accounts_snapshot(host, &state.vendors, &state.data_dir).await?,
        ),
        ACCOUNT_REMOVE => {
            accounts::account_remove(host, decode(input)?).await?;
            Ok(json!({ "ok": true }))
        }
        ACCOUNT_SET_PREFERRED => {
            accounts::account_set_preferred(host, decode(input)?).await?;
            Ok(json!({ "ok": true }))
        }
        ACCOUNT_CLEAR_LIMIT => {
            accounts::account_clear_limit(host, decode(input)?).await?;
            Ok(json!({ "ok": true }))
        }
        LIST_MODELS => encode(&accounts::list_models(
            &state.vendors,
            &state.data_dir,
            &decode(input)?,
        )?),
        SIGNIN_START => signin_start(state, host, decode(input)?).await,
        SIGNIN_FINISH => signin_finish(state, host, decode(input)?).await,
        SIGNIN_CANCEL => signin_cancel(state, host, decode(input)?).await,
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
    let pending = vendor
        .signin_start(&state.data_dir, &req, state.ui_notifier())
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
    accounts::record_signin_completed(host, &completed).await?;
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
