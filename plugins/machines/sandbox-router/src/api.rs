use nacho_contracts::agent::ClearRes;
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::runtime::{
    ComputeState, ComputeStatus, PullChangesRes, RegisterRuntimeReq, RuntimeDeploymentInventory,
    RuntimeReadiness, RuntimeTarget, UnregisterRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use sandbox_contracts::{
    ERR_NEEDS_VM, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureReq, SandboxListToolsReq,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, SessionLocks, call_void, decode, encode};
use crate::manifest::{
    ID, LOCAL_RUNTIME_ID, NAMESPACE, POLICY_KEY, RUNTIME_ID, SERVICE, TOPIC_TICK, USAGE_PREFIX,
};
use crate::policy::{MonthlyUsage, PinRecord, RouterPolicy, pin_key, tool_requires_vm};
use crate::router;
use crate::store;

#[derive(Debug, Deserialize)]
struct SessionIdReq {
    session_id: String,
}

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    register_target(host).await?;
    router::schedule_tick(host).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    router::cancel_tick(host).await;
    let req = UnregisterRuntimeReq {
        id: RUNTIME_ID.to_owned(),
    };
    let _ = call_void(host, services::RUNTIMES, "unregister", &req).await;
    Ok(())
}

pub(crate) async fn on_event<H: Host>(host: &H, locks: &SessionLocks, topic: &str) {
    if topic != TOPIC_TICK {
        return;
    }
    router::reconcile_tick(host, locks).await;
    router::schedule_tick(host).await;
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    locks: &SessionLocks,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "configure" => configure(host, decode(input)?).await,
        "get_policy" => encode(&router::load_policy(host).await?),
        "list_pins" => encode(&router::list_pins(host).await?),
        "get_usage" => get_usage(host).await,
        "unpin_session" => unpin_session(host, locks, decode(input)?).await,
        "ui_action" => ui_action(host, decode(input)?).await,
        _ => dispatch_routed(host, locks, method, input).await,
    }
}

async fn dispatch_routed<H: Host>(
    host: &H,
    locks: &SessionLocks,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        METHOD_SANDBOX_ENSURE => {
            let req: SandboxEnsureReq = decode(input)?;
            let (_, reply) = router::ensure_pinned(host, locks, &req.session_id).await?;
            Ok(reply)
        }
        METHOD_SANDBOX_LIST_TOOLS => list_tools(host, locks, decode(input)?).await,
        METHOD_SANDBOX_INVOKE_TOOL => invoke_tool(host, locks, input).await,
        METHOD_SANDBOX_CAPACITY => capacity(host).await,
        "run_turn" | "resume" | "cancel_turn" => Err(HostError::new(
            "unsupported_direct_turn",
            "sandbox-router implements the sandbox seam (durable-loop runs locally)",
        )),
        "sleep_compute" => sleep_compute(host, locks, input).await,
        "clear" => clear_session(host, locks, input).await,
        "compute_status" | "pull_changes" | "remote_git_status" | "remote_git_diff" => {
            forward_pinned(host, method, input).await
        }
        _ => Err(unknown(SERVICE, method)),
    }
}

async fn list_tools<H: Host>(
    host: &H,
    locks: &SessionLocks,
    req: SandboxListToolsReq,
) -> Result<Value, HostError> {
    if let Some(pin) = router::load_pin(host, &req.session_id).await? {
        return list_tools_on_pin(host, &pin, &req).await;
    }
    let policy = router::load_policy(host).await?;
    if !policy.isolate_first {
        let (pin, _) = router::ensure_pinned(host, locks, &req.session_id).await?;
        return list_tools_on_pin(host, &pin, &req).await;
    }
    match router::resolve_isolate_service(host, &policy).await {
        Some(service) => {
            host.call(&service, METHOD_SANDBOX_LIST_TOOLS, encode(&req)?)
                .await
        }
        None if router::allows_local_isolate(&policy) => {
            host.call(services::TOOLS, "list_defs", json!({ "host_only": true }))
                .await
        }
        None => {
            let (pin, _) = router::ensure_pinned(host, locks, &req.session_id).await?;
            list_tools_on_pin(host, &pin, &req).await
        }
    }
}

async fn list_tools_on_pin<H: Host>(
    host: &H,
    pin: &PinRecord,
    req: &SandboxListToolsReq,
) -> Result<Value, HostError> {
    if pin.runtime_id == LOCAL_RUNTIME_ID {
        host.call(services::TOOLS, "list_defs", json!({ "host_only": true }))
            .await
    } else {
        host.call(&pin.service, METHOD_SANDBOX_LIST_TOOLS, encode(req)?)
            .await
    }
}

async fn invoke_tool<H: Host>(
    host: &H,
    locks: &SessionLocks,
    input: Value,
) -> Result<Value, HostError> {
    let sid = session_id_of(&input)?;
    if router::load_pin(host, &sid).await?.is_some() {
        let (pin, _) = router::ensure_pinned(host, locks, &sid).await?;
        return invoke_on_pin(host, &pin, input).await;
    }
    let policy = router::load_policy(host).await?;
    let tool_name = input
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = input.get("arguments").unwrap_or(&Value::Null);
    if !policy.isolate_first || tool_requires_vm(&policy, tool_name, arguments) {
        let (pin, _) = router::ensure_pinned(host, locks, &sid).await?;
        return invoke_on_pin(host, &pin, input).await;
    }
    invoke_isolate_or_promote(host, locks, &policy, &sid, input).await
}

async fn invoke_isolate_or_promote<H: Host>(
    host: &H,
    locks: &SessionLocks,
    policy: &RouterPolicy,
    sid: &str,
    input: Value,
) -> Result<Value, HostError> {
    let isolate_service = router::resolve_isolate_service(host, policy).await;
    if isolate_service.is_none() && !router::allows_local_isolate(policy) {
        let (pin, _) = router::ensure_pinned(host, locks, sid).await?;
        return invoke_on_pin(host, &pin, input).await;
    }
    let first = match isolate_service.as_deref() {
        Some(service) => {
            host.call(service, METHOD_SANDBOX_INVOKE_TOOL, input.clone())
                .await
        }
        None => {
            host.call(services::TOOLS, "invoke", with_host_only(input.clone()))
                .await
        }
    };
    match first {
        Ok(val) => Ok(val),
        Err(err) if is_promotion_error(&err) => {
            let (pin, _) = router::ensure_pinned(host, locks, sid).await?;
            if pin.runtime_id == LOCAL_RUNTIME_ID && isolate_service.is_none() {
                return Err(err);
            }
            invoke_on_pin(host, &pin, input).await
        }
        Err(err) => Err(err),
    }
}

async fn invoke_on_pin<H: Host>(
    host: &H,
    pin: &PinRecord,
    input: Value,
) -> Result<Value, HostError> {
    if pin.runtime_id == LOCAL_RUNTIME_ID {
        host.call(services::TOOLS, "invoke", with_host_only(input))
            .await
    } else {
        host.call(&pin.service, METHOD_SANDBOX_INVOKE_TOOL, input)
            .await
    }
}

fn with_host_only(mut input: Value) -> Value {
    if let Some(map) = input.as_object_mut() {
        map.insert("host_only".to_owned(), Value::Bool(true));
    }
    input
}

fn is_promotion_error(err: &HostError) -> bool {
    matches!(
        err.code.as_str(),
        ERR_NEEDS_VM | "unknown_tool" | "tool_not_found"
    )
}

async fn ui_action<H: Host>(host: &H, req: UiActionReq) -> Result<Value, HostError> {
    match req.action_id.as_str() {
        "configure" => configure(host, decode(req.payload)?).await,
        other => encode(&UiActionRes {
            ok: false,
            message: Some(format!("unsupported action {other}")),
            data: Value::Null,
        }),
    }
}

async fn configure<H: Host>(host: &H, policy: RouterPolicy) -> Result<Value, HostError> {
    store::put(host, NAMESPACE, POLICY_KEY, &policy).await?;
    register_target(host).await?;
    emit_updated(host).await?;
    encode(&UiActionRes {
        ok: true,
        message: Some(format!(
            "Configured sandbox router ({} tier(s))",
            policy.tiers.len()
        )),
        data: encode(&policy)?,
    })
}

async fn get_usage<H: Host>(host: &H) -> Result<Value, HostError> {
    let entries: Vec<(String, MonthlyUsage)> = store::list(host, NAMESPACE, USAGE_PREFIX).await?;
    let map: std::collections::BTreeMap<String, MonthlyUsage> = entries
        .into_iter()
        .map(|(k, v)| (k.strip_prefix(USAGE_PREFIX).unwrap_or(&k).to_owned(), v))
        .collect();
    encode(&map)
}

async fn unpin_session<H: Host>(
    host: &H,
    locks: &SessionLocks,
    req: SessionIdReq,
) -> Result<Value, HostError> {
    {
        let _guard = locks.lock_session(&req.session_id).await;
        if let Some(mut pin) = router::load_pin(host, &req.session_id).await? {
            let _ = router::settle_active_usage(host, &mut pin, false).await;
            if pin.runtime_id != LOCAL_RUNTIME_ID {
                let _ = host
                    .call(
                        &pin.service,
                        "sleep_compute",
                        json!({ "session_id": req.session_id }),
                    )
                    .await;
            }
            store::delete(host, NAMESPACE, &pin_key(&req.session_id)).await?;
        }
    }
    locks.evict(&req.session_id);
    emit_updated(host).await?;
    Ok(json!({ "unpinned": true, "session_id": req.session_id }))
}

async fn sleep_compute<H: Host>(
    host: &H,
    locks: &SessionLocks,
    input: Value,
) -> Result<Value, HostError> {
    let sid = session_id_of(&input)?;
    let _guard = locks.lock_session(&sid).await;
    let Some(mut pin) = router::load_pin(host, &sid).await? else {
        return encode(&ComputeStatus {
            session_id: sid,
            runtime_id: RUNTIME_ID.to_owned(),
            state: ComputeState::None,
            ..ComputeStatus::default()
        });
    };
    if pin.runtime_id == LOCAL_RUNTIME_ID {
        return encode(&ComputeStatus {
            session_id: sid,
            runtime_id: LOCAL_RUNTIME_ID.to_owned(),
            state: ComputeState::None,
            ..ComputeStatus::default()
        });
    }
    let reply = host.call(&pin.service, "sleep_compute", input).await?;
    let _ = router::settle_active_usage(host, &mut pin, false).await;
    store::put(host, NAMESPACE, &pin_key(&sid), &pin).await?;
    Ok(reply)
}

async fn clear_session<H: Host>(
    host: &H,
    locks: &SessionLocks,
    input: Value,
) -> Result<Value, HostError> {
    let sid = session_id_of(&input)?;
    {
        let _guard = locks.lock_session(&sid).await;
        if let Some(mut pin) = router::load_pin(host, &sid).await? {
            let _ = router::settle_active_usage(host, &mut pin, false).await;
            if pin.runtime_id != LOCAL_RUNTIME_ID {
                let _ = host.call(&pin.service, "clear", input).await;
            }
            store::delete(host, NAMESPACE, &pin_key(&sid)).await?;
        }
    }
    locks.evict(&sid);
    emit_updated(host).await?;
    encode(&ClearRes {
        session_id: sid,
        cleared: true,
    })
}

async fn forward_pinned<H: Host>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let sid = session_id_of(&input)?;
    let pin = router::load_pin(host, &sid).await?;
    if let Some(ref record) = pin
        && record.runtime_id != LOCAL_RUNTIME_ID
    {
        return host.call(&record.service, method, input).await;
    }
    match method {
        "compute_status" => {
            let policy = router::load_policy(host).await.unwrap_or_default();
            let is_local_pin = pin.is_some();
            encode(&ComputeStatus {
                session_id: sid,
                runtime_id: if is_local_pin {
                    LOCAL_RUNTIME_ID.to_owned()
                } else {
                    RUNTIME_ID.to_owned()
                },
                state: ComputeState::None,
                tier: (!is_local_pin && policy.isolate_first).then(|| "isolate".to_owned()),
                ..ComputeStatus::default()
            })
        }
        "pull_changes" => encode(&PullChangesRes::default()),
        "remote_git_status" => encode(&GitStatusRes::default()),
        "remote_git_diff" => encode(&GitDiffRes::default()),
        _ => Err(unknown(SERVICE, method)),
    }
}

async fn capacity<H: Host>(host: &H) -> Result<Value, HostError> {
    let policy = router::load_policy(host).await?;
    let ready = router::list_ready_runtimes(host).await;
    let pins = router::list_pins(host).await?;
    let active_sessions = u32::try_from(
        pins.iter().filter(|p| p.active_since_ms.is_some()).count(),
    )
    .unwrap_or(u32::MAX);
    let healthy = policy.fallback_local
        || router::effective_vm_tiers(&policy, &ready)
            .iter()
            .any(|t| ready.iter().any(|rt| rt.id == t.runtime_id));
    encode(&SandboxCapacityRes {
        available_slots: None,
        active_sessions,
        healthy,
    })
}

async fn register_target<H: Host>(host: &H) -> Result<(), HostError> {
    let policy = router::load_policy(host).await?;
    let pins = router::list_pins(host).await.unwrap_or_default();
    let active = u32::try_from(
        pins.iter().filter(|p| p.active_since_ms.is_some()).count(),
    )
    .unwrap_or(u32::MAX);
    let total = u32::try_from(pins.len()).unwrap_or(u32::MAX);
    let enabled_tiers = if policy.tiers.is_empty() {
        let ready = router::list_ready_runtimes(host).await;
        router::effective_vm_tiers(&policy, &ready).len()
    } else {
        policy.tiers.iter().filter(|t| t.enabled).count()
    };
    let target = RuntimeTarget {
        id: RUNTIME_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Auto (Sandbox Router)".to_owned(),
        icon: "layers".to_owned(),
        description: "Routes sessions across configured sandbox runtimes by priority and budget"
            .to_owned(),
        priority: 90,
        readiness: RuntimeReadiness::Ready,
        status_detail: Some(format!("{enabled_tiers} tier(s), {active} active")),
        connect_action: Some("configure".to_owned()),
        connect_label: Some("Configure tiers".to_owned()),
        disconnect_action: None,
        deploy_plan: None,
        auth_prompt: None,
        inventory: Some(RuntimeDeploymentInventory {
            runtime_id: RUNTIME_ID.to_owned(),
            active_instances: active,
            standby_instances: total.saturating_sub(active),
            total_instances: total,
            ..RuntimeDeploymentInventory::default()
        }),
    };
    call_void(
        host,
        services::RUNTIMES,
        "register",
        &RegisterRuntimeReq { target },
    )
    .await
}

async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(
        topics::UI_UPDATED,
        json!({ "kind": "runtime", "id": RUNTIME_ID }),
    )
    .await
}

fn session_id_of(input: &Value) -> Result<String, HostError> {
    let sid = input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if sid.is_empty() {
        return Err(HostError::new("invalid_input", "session_id is required"));
    }
    Ok(sid.to_owned())
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new("unknown_method", format!("unsupported call {service}.{method}"))
}
