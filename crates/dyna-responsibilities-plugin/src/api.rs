use dyna_caller::CallerPolicy;
use serde_json::{Value, json};

use crate::host::{Gate, Host, HostError, decode, encode};
use crate::manifest::{SERVICE, TOPIC_TRANSFER, TOPIC_TRANSFERRED};
use crate::models::{
    HoldRecord, HoldReq, HoldRes, HolderOfReq, HolderOfRes, ListReq, ListRes, ProgressReq,
    ProgressRes, ReleaseReq, ReleaseRes, TransferHookPayload, TransferReq, TransferRes,
    TransferredEvent,
};
use crate::store::{delete_hold, get_hold, list_session_holds, put_hold};

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_any("hold")
        .allow_any("release")
        .allow_any("progress")
        .allow_any("holder_of")
}

#[derive(Clone, Copy)]
pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    let CallMeta {
        caller,
        service,
        method,
    } = meta;
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    match method {
        "hold" => encode(&hold(host, gate, caller, decode(input)?).await?),
        "release" => encode(&release(host, gate, caller, decode(input)?).await?),
        "progress" => encode(&progress(host, gate, caller, decode(input)?).await?),
        "list" => encode(&list(host, decode(input)?).await?),
        "holder_of" => encode(&holder_of(host, decode(input)?).await?),
        "transfer" => encode(&transfer(host, gate, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {service}.{method}"),
        )),
    }
}

pub(crate) async fn hold<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    caller: Option<&str>,
    req: HoldReq,
) -> Result<HoldRes, HostError> {
    let caller_id = require_caller(caller, "hold")?;
    require_non_empty(&req.session_id, "session_id")?;
    require_non_empty(&req.kind, "kind")?;
    require_non_empty(&req.id, "id")?;
    if req.kind.contains(':') {
        return Err(HostError::new("invalid_args", "kind cannot contain ':'"));
    }
    let _hold = gate.hold().await;
    let now = host.now_ms();
    let record = match get_hold(host, &req.kind, &req.id).await? {
        Some(mut existing) => {
            check_owner(caller_id, &existing)?;
            existing.session_id = req.session_id.clone();
            existing.label = req.label.clone();
            existing.last_progress_at_ms = now;
            if let Some(metadata) = req.metadata.clone() {
                existing.metadata = metadata;
            }
            existing
        }
        None => HoldRecord {
            id: req.id.clone(),
            kind: req.kind.clone(),
            owner_plugin: caller_id.to_owned(),
            session_id: req.session_id.clone(),
            label: req.label.clone(),
            created_at_ms: now,
            last_progress_at_ms: now,
            metadata: req.metadata.clone().unwrap_or_else(|| json!({})),
        },
    };
    put_hold(host, &record).await?;
    Ok(HoldRes { hold: record })
}

pub(crate) async fn release<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    caller: Option<&str>,
    req: ReleaseReq,
) -> Result<ReleaseRes, HostError> {
    let caller_id = require_caller(caller, "release")?;
    require_non_empty(&req.session_id, "session_id")?;
    require_non_empty(&req.kind, "kind")?;
    require_non_empty(&req.id, "id")?;
    let _hold = gate.hold().await;
    let Some(existing) = get_hold(host, &req.kind, &req.id).await? else {
        return Ok(ReleaseRes { released: false });
    };
    if existing.session_id != req.session_id {
        return Ok(ReleaseRes { released: false });
    }
    check_owner(caller_id, &existing)?;
    delete_hold(host, &req.kind, &req.id).await?;
    Ok(ReleaseRes { released: true })
}

pub(crate) async fn progress<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    caller: Option<&str>,
    req: ProgressReq,
) -> Result<ProgressRes, HostError> {
    let caller_id = require_caller(caller, "progress")?;
    require_non_empty(&req.session_id, "session_id")?;
    require_non_empty(&req.kind, "kind")?;
    require_non_empty(&req.id, "id")?;
    let _hold = gate.hold().await;
    let Some(mut existing) = get_hold(host, &req.kind, &req.id).await? else {
        return Ok(ProgressRes {
            updated: false,
            last_progress_at_ms: 0,
        });
    };
    if existing.session_id != req.session_id {
        return Ok(ProgressRes {
            updated: false,
            last_progress_at_ms: 0,
        });
    }
    check_owner(caller_id, &existing)?;
    let now = host.now_ms();
    existing.last_progress_at_ms = now;
    if let Some(label) = req.label.as_ref() {
        existing.label = label.clone();
    }
    put_hold(host, &existing).await?;
    Ok(ProgressRes {
        updated: true,
        last_progress_at_ms: now,
    })
}

pub(crate) async fn list<H: Host + ?Sized>(
    host: &H,
    req: ListReq,
) -> Result<ListRes, HostError> {
    require_non_empty(&req.session_id, "session_id")?;
    let mut holds = list_session_holds(host, &req.session_id).await?;
    if let Some(kind) = req.kind.as_deref() {
        holds.retain(|h| h.kind == kind);
    }
    sort_holds(&mut holds);
    Ok(ListRes { holds })
}

pub(crate) async fn holder_of<H: Host + ?Sized>(
    host: &H,
    req: HolderOfReq,
) -> Result<HolderOfRes, HostError> {
    require_non_empty(&req.kind, "kind")?;
    require_non_empty(&req.id, "id")?;
    Ok(HolderOfRes {
        hold: get_hold(host, &req.kind, &req.id).await?,
    })
}

pub(crate) async fn transfer<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    req: TransferReq,
) -> Result<TransferRes, HostError> {
    require_non_empty(&req.from_session_id, "from_session_id")?;
    require_non_empty(&req.to_session_id, "to_session_id")?;
    if req.from_session_id == req.to_session_id {
        return Ok(TransferRes {
            transferred: Vec::new(),
        });
    }
    let mut matching = list_session_holds(host, &req.from_session_id).await?;
    if let Some(kinds) = req.kinds.as_deref() {
        matching.retain(|h| kinds.iter().any(|k| k == &h.kind));
    }
    if matching.is_empty() {
        return Ok(TransferRes {
            transferred: Vec::new(),
        });
    }
    sort_holds(&mut matching);
    run_transfer_veto_hook(host, &req, &matching).await?;
    let mut transferred = Vec::with_capacity(matching.len());
    let mut failure = None;
    {
        let _hold = gate.hold().await;
        let now = host.now_ms();
        for candidate in matching {
            let current = match get_hold(host, &candidate.kind, &candidate.id).await {
                Ok(Some(current)) if current.session_id == req.from_session_id => current,
                Ok(_) => continue,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            };
            let mut moved = current;
            moved.session_id = req.to_session_id.clone();
            moved.last_progress_at_ms = now;
            if let Err(err) = put_hold(host, &moved).await {
                failure = Some(err);
                break;
            }
            transferred.push(moved);
        }
    }
    if !transferred.is_empty() {
        emit_transferred(host, &req, &transferred).await;
    }
    if let Some(err) = failure {
        return Err(err);
    }
    Ok(TransferRes { transferred })
}

async fn run_transfer_veto_hook<H: Host + ?Sized>(
    host: &H,
    req: &TransferReq,
    holds: &[HoldRecord],
) -> Result<(), HostError> {
    let payload = TransferHookPayload {
        from_session_id: req.from_session_id.clone(),
        to_session_id: req.to_session_id.clone(),
        holds: holds.to_vec(),
        veto: false,
        reason: String::new(),
    };
    let response = host.emit_intercept(TOPIC_TRANSFER, encode(&payload)?).await?;
    if let Some(val) = response {
        let hook: TransferHookPayload = decode(val)?;
        if hook.veto {
            let reason = if hook.reason.is_empty() {
                "transfer vetoed".to_owned()
            } else {
                hook.reason
            };
            return Err(HostError::new("transfer_refused", reason));
        }
    }
    Ok(())
}

async fn emit_transferred<H: Host + ?Sized>(
    host: &H,
    req: &TransferReq,
    holds: &[HoldRecord],
) {
    let event = TransferredEvent {
        from_session_id: req.from_session_id.clone(),
        to_session_id: req.to_session_id.clone(),
        holds: holds.to_vec(),
    };
    if let Ok(encoded) = encode(&event) {
        let _ = host.emit(TOPIC_TRANSFERRED, encoded).await;
    }
}

fn sort_holds(holds: &mut [HoldRecord]) {
    holds.sort_by(|a, b| (a.kind.as_str(), a.id.as_str()).cmp(&(b.kind.as_str(), b.id.as_str())));
}

fn require_caller<'a>(caller: Option<&'a str>, method: &str) -> Result<&'a str, HostError> {
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    caller
        .filter(|id| !id.is_empty())
        .ok_or_else(|| HostError::new("forbidden", "caller plugin identity required"))
}

fn check_owner(caller: &str, hold: &HoldRecord) -> Result<(), HostError> {
    if hold.owner_plugin == caller {
        return Ok(());
    }
    Err(HostError::new(
        "forbidden",
        format!(
            "caller {caller:?} cannot mutate hold ({}, {}) owned by {:?}",
            hold.kind, hold.id, hold.owner_plugin
        ),
    ))
}

fn require_non_empty(value: &str, field: &str) -> Result<(), HostError> {
    if value.is_empty() {
        return Err(HostError::new(
            "invalid_args",
            format!("{field} cannot be empty"),
        ));
    }
    Ok(())
}
