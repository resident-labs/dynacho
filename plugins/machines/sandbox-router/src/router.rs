use nacho_contracts::runtime::{
    ComputeSessionReq, ComputeState, ComputeStatus, ListRuntimesRes, RuntimeReadiness,
    RuntimeTarget,
};
use nacho_contracts::services;
use sandbox_contracts::{
    METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, SandboxCapacityRes, SandboxEnsureReq,
    SandboxEnsureRes, SandboxTier,
};
use serde_json::{Value, json};

use crate::host::{Host, HostError, SessionLocks, call_json, encode};
use crate::manifest::{
    HOST_FALLBACK_RUNTIME_ID, ID, NAMESPACE, PIN_PREFIX, POLICY_KEY, RUNTIME_ID, SERVICE,
    TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_TICK,
};
use crate::policy::{
    MonthlyUsage, PinRecord, RouterPolicy, TierConfig, accrue_usage, elapsed_billable_secs,
    is_over_budget, pin_key, usage_key,
};
use crate::store;

pub(crate) async fn load_policy<H: Host>(host: &H) -> Result<RouterPolicy, HostError> {
    Ok(store::get(host, NAMESPACE, POLICY_KEY)
        .await?
        .unwrap_or_default())
}

pub(crate) async fn load_pin<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<PinRecord>, HostError> {
    store::get(host, NAMESPACE, &pin_key(session_id)).await
}

pub(crate) async fn list_pins<H: Host>(host: &H) -> Result<Vec<PinRecord>, HostError> {
    let entries: Vec<(String, PinRecord)> = store::list(host, NAMESPACE, PIN_PREFIX).await?;
    Ok(entries.into_iter().map(|(_, rec)| rec).collect())
}

fn is_unsupported_method(err: &HostError) -> bool {
    matches!(
        err.code.as_str(),
        "unknown_method" | "unknown_service" | "service_not_found"
    )
}

async fn supports_sandbox_seam<H: Host>(host: &H, rt: &RuntimeTarget) -> bool {
    match call_json::<_, _, SandboxCapacityRes>(
        host,
        &rt.service,
        METHOD_SANDBOX_CAPACITY,
        &Value::Null,
    )
    .await
    {
        Ok(_) => true,
        Err(err) if err.code == "unknown_method" => {
            let probe = json!({ "session_id": "" });
            match host.call(&rt.service, METHOD_SANDBOX_ENSURE, probe).await {
                Ok(_) => true,
                Err(ensure_err) => !is_unsupported_method(&ensure_err),
            }
        }
        Err(_) => false,
    }
}

pub(crate) async fn list_ready_runtimes<H: Host>(host: &H) -> Vec<RuntimeTarget> {
    let Ok(listed) = call_json::<_, _, ListRuntimesRes>(host, services::RUNTIMES, "list", &Value::Null).await else {
        return Vec::new();
    };
    let mut capable = Vec::new();
    for rt in listed.runtimes {
        if rt.readiness != RuntimeReadiness::Ready
            || rt.id == RUNTIME_ID
            || rt.id == HOST_FALLBACK_RUNTIME_ID
            || rt.service == SERVICE
        {
            continue;
        }
        if supports_sandbox_seam(host, &rt).await {
            capable.push(rt);
        }
    }
    capable
}

pub(crate) fn allows_host_isolate(policy: &RouterPolicy) -> bool {
    policy.fallback_local
        && policy
            .isolate_runtime_id
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
}

pub(crate) async fn resolve_isolate_service<H: Host>(
    host: &H,
    policy: &RouterPolicy,
) -> Option<String> {
    let ready = list_ready_runtimes(host).await;
    if let Some(id) = policy.isolate_runtime_id.as_deref().map(str::trim) {
        if id.is_empty() {
            return None;
        }
        return ready
            .iter()
            .find(|rt| rt.id == id)
            .map(|rt| rt.service.clone());
    }
    let mut isolate_tiers: Vec<&TierConfig> = policy
        .tiers
        .iter()
        .filter(|tier| tier.enabled && tier.tier == SandboxTier::Isolate)
        .collect();
    isolate_tiers.sort_by_key(|tier| tier.priority);
    isolate_tiers.into_iter().find_map(|tier| {
        ready
            .iter()
            .find(|rt| rt.id == tier.runtime_id)
            .map(|rt| rt.service.clone())
    })
}

pub(crate) async fn ensure_pinned<H: Host>(
    host: &H,
    locks: &SessionLocks,
    session_id: &str,
) -> Result<(PinRecord, Value), HostError> {
    let _guard = locks.lock_session(session_id).await;
    let ready = list_ready_runtimes(host).await;
    if let Some(mut pin) = load_pin(host, session_id).await? {
        return wake_existing_pin(host, &ready, &mut pin).await;
    }
    place_new_session(host, &ready, session_id).await
}

async fn wake_existing_pin<H: Host>(
    host: &H,
    ready: &[RuntimeTarget],
    pin: &mut PinRecord,
) -> Result<(PinRecord, Value), HostError> {
    if pin.is_host_fallback() {
        return Ok((pin.clone(), host_fallback_ensure_reply(&pin.session_id)?));
    }
    if !ready.iter().any(|rt| rt.id == pin.runtime_id) {
        return Err(HostError::new(
            "pinned_backend_unavailable",
            format!(
                "session '{}' is pinned to '{}' which is not ready; re-enable it or call unpin_session",
                pin.session_id, pin.runtime_id
            ),
        ));
    }
    let req = SandboxEnsureReq {
        session_id: pin.session_id.clone(),
    };
    let reply = host
        .call(&pin.service, METHOD_SANDBOX_ENSURE, encode(&req)?)
        .await?;
    if pin.active_since_ms.is_none() {
        pin.active_since_ms = Some(host.now_ms());
        store::put(host, NAMESPACE, &pin_key(&pin.session_id), pin).await?;
    }
    Ok((pin.clone(), reply))
}

pub(crate) fn effective_vm_tiers(policy: &RouterPolicy, ready: &[RuntimeTarget]) -> Vec<TierConfig> {
    if !policy.tiers.is_empty() {
        let mut tiers: Vec<TierConfig> = policy
            .tiers
            .iter()
            .filter(|tier| tier.enabled && tier.tier == SandboxTier::Vm)
            .cloned()
            .collect();
        tiers.sort_by_key(|tier| tier.priority);
        return tiers;
    }
    let mut discovered: Vec<&RuntimeTarget> = ready.iter().collect();
    discovered.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
    discovered
        .into_iter()
        .map(|rt| TierConfig {
            runtime_id: rt.id.clone(),
            priority: rt.priority,
            enabled: true,
            tier: SandboxTier::Vm,
            max_concurrent: None,
            monthly_budget: crate::policy::MonthlyBudget::Unlimited,
        })
        .collect()
}

async fn place_new_session<H: Host>(
    host: &H,
    ready: &[RuntimeTarget],
    session_id: &str,
) -> Result<(PinRecord, Value), HostError> {
    let policy = load_policy(host).await?;
    let pins = list_pins(host).await?;
    let tiers = effective_vm_tiers(&policy, ready);
    let now_ms = host.now_ms();
    for tier in &tiers {
        let Some(target) = ready.iter().find(|rt| rt.id == tier.runtime_id) else {
            continue;
        };
        if !tier_has_capacity(host, tier, target, &pins, now_ms).await {
            continue;
        }
        let req = SandboxEnsureReq {
            session_id: session_id.to_owned(),
        };
        let Ok(reply) = host
            .call(&target.service, METHOD_SANDBOX_ENSURE, encode(&req)?)
            .await
        else {
            continue;
        };
        let pin = PinRecord {
            session_id: session_id.to_owned(),
            runtime_id: target.id.clone(),
            service: target.service.clone(),
            host_fallback: false,
            pinned_at_ms: now_ms,
            active_since_ms: Some(now_ms),
        };
        store::put(host, NAMESPACE, &pin_key(session_id), &pin).await?;
        return Ok((pin, reply));
    }
    if policy.fallback_local {
        return pin_host_fallback(host, session_id, now_ms).await;
    }
    Err(HostError::new(
        "no_sandbox_capacity",
        "no configured sandbox backend has available capacity or remaining budget",
    ))
}

async fn pin_host_fallback<H: Host>(
    host: &H,
    session_id: &str,
    now_ms: u64,
) -> Result<(PinRecord, Value), HostError> {
    let pin = PinRecord {
        session_id: session_id.to_owned(),
        runtime_id: HOST_FALLBACK_RUNTIME_ID.to_owned(),
        service: String::new(),
        host_fallback: true,
        pinned_at_ms: now_ms,
        active_since_ms: None,
    };
    store::put(host, NAMESPACE, &pin_key(session_id), &pin).await?;
    Ok((pin, host_fallback_ensure_reply(session_id)?))
}

fn host_fallback_ensure_reply(session_id: &str) -> Result<Value, HostError> {
    encode(&SandboxEnsureRes {
        session_id: session_id.to_owned(),
        runtime_id: HOST_FALLBACK_RUNTIME_ID.to_owned(),
        ready: true,
        detail: Some("fallback_local".to_owned()),
    })
}

async fn tier_has_capacity<H: Host>(
    host: &H,
    tier: &TierConfig,
    target: &RuntimeTarget,
    pins: &[PinRecord],
    now_ms: u64,
) -> bool {
    let usage: MonthlyUsage = store::get(host, NAMESPACE, &usage_key(now_ms, &tier.runtime_id))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if is_over_budget(tier, &usage) {
        return false;
    }
    if let Some(limit) = tier.max_concurrent {
        let active = u32::try_from(
            pins.iter()
                .filter(|p| p.runtime_id == tier.runtime_id && p.active_since_ms.is_some())
                .count(),
        )
        .unwrap_or(u32::MAX);
        if active >= limit {
            return false;
        }
    }
    if let Ok(cap) = call_json::<_, _, SandboxCapacityRes>(
        host,
        &target.service,
        METHOD_SANDBOX_CAPACITY,
        &Value::Null,
    )
    .await
        && (!cap.healthy || cap.available_slots == Some(0))
    {
        return false;
    }
    true
}

pub(crate) async fn settle_active_usage<H: Host>(
    host: &H,
    pin: &mut PinRecord,
    keep_active: bool,
) -> Result<(), HostError> {
    let Some(since_ms) = pin.active_since_ms else {
        return Ok(());
    };
    let now_ms = host.now_ms();
    let elapsed = elapsed_billable_secs(since_ms, now_ms);
    if elapsed > 0 {
        let policy = load_policy(host).await?;
        let tier = policy.tiers.iter().find(|t| t.runtime_id == pin.runtime_id);
        let key = usage_key(now_ms, &pin.runtime_id);
        let mut usage: MonthlyUsage = store::get(host, NAMESPACE, &key)
            .await?
            .unwrap_or_default();
        accrue_usage(&mut usage, tier, elapsed, now_ms);
        store::put(host, NAMESPACE, &key, &usage).await?;
    }
    pin.active_since_ms = keep_active.then_some(now_ms);
    Ok(())
}

pub(crate) async fn reconcile_tick<H: Host>(host: &H, locks: &SessionLocks) {
    let Ok(pins) = list_pins(host).await else {
        return;
    };
    for pin in pins {
        if pin.active_since_ms.is_none() {
            continue;
        }
        let _guard = locks.lock_session(&pin.session_id).await;
        let Ok(Some(mut current)) = load_pin(host, &pin.session_id).await else {
            continue;
        };
        if current.active_since_ms.is_none() {
            continue;
        }
        let req = ComputeSessionReq {
            session_id: current.session_id.clone(),
        };
        let awake = call_json::<_, _, ComputeStatus>(host, &current.service, "compute_status", &req)
            .await
            .is_ok_and(|st| st.state == ComputeState::Awake);
        let _ = settle_active_usage(host, &mut current, awake).await;
        let _ = store::put(host, NAMESPACE, &pin_key(&current.session_id), &current).await;
    }
}

pub(crate) async fn schedule_tick<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TIMER,
            "schedule",
            json!({
                "id": TICK_TIMER_ID,
                "delay_ms": TICK_INTERVAL_MS,
                "topic": TOPIC_TICK,
                "payload": {},
                "owner_plugin_id": ID,
            }),
        )
        .await;
}

pub(crate) async fn cancel_tick<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TIMER,
            "cancel",
            json!({ "id": TICK_TIMER_ID, "owner_plugin_id": ID }),
        )
        .await;
}
