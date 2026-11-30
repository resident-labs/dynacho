use dyna_caller::CallerPolicy;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{SERVICE, TOPIC_TRANSFER, TOPIC_TRANSFERRED};
use crate::models::{
    HoldRecord, HoldReq, HoldRes, ListReq, ListRes, ProgressReq, ProgressRes, ReleaseReq,
    ReleaseRes, TransferHookPayload, TransferReq, TransferRes, TransferredEvent,
};
use crate::store::{
    MAX_CAS_ATTEMPTS, NS_SESS, cas_exhausted, commit_batch, get_session_holds, is_cas_conflict,
    put_op, sess_key,
};

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_any("hold")
        .allow_any("release")
        .allow_any("progress")
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    match method {
        "hold" => encode(&hold(host, caller, decode(input)?).await?),
        "release" => encode(&release(host, caller, decode(input)?).await?),
        "progress" => encode(&progress(host, caller, decode(input)?).await?),
        "list" => encode(&list(host, decode(input)?).await?),
        "transfer" => encode(&transfer(host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {service}.{method}"),
        )),
    }
}

pub(crate) async fn hold<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: HoldReq,
) -> Result<HoldRes, HostError> {
    let caller_id = require_caller(caller, "hold")?;
    require_non_empty(&req.session_id, "session_id")?;
    require_non_empty(&req.kind, "kind")?;
    require_non_empty(&req.id, "id")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut sess_v = get_session_holds(host, &req.session_id).await?;
        let now = host.now_ms();
        let record = upsert_hold(&mut sess_v.value.holds, caller_id, &req, now)?;
        let op = put_op(NS_SESS, sess_key(&req.session_id), &sess_v.value, Some(sess_v.version))?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(HoldRes { hold: record }),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("hold"))
}

fn upsert_hold(
    holds: &mut Vec<HoldRecord>,
    caller: &str,
    req: &HoldReq,
    now_ms: i64,
) -> Result<HoldRecord, HostError> {
    if let Some(existing) = holds.iter_mut().find(|h| h.kind == req.kind && h.id == req.id) {
        check_owner(caller, existing)?;
        existing.label = req.label.clone();
        existing.last_progress_at_ms = now_ms;
        if let Some(metadata) = req.metadata.clone() {
            existing.metadata = metadata;
        }
        return Ok(existing.clone());
    }
    let record = HoldRecord {
        id: req.id.clone(),
        kind: req.kind.clone(),
        owner_plugin: caller.to_owned(),
        session_id: req.session_id.clone(),
        label: req.label.clone(),
        created_at_ms: now_ms,
        last_progress_at_ms: now_ms,
        metadata: req.metadata.clone().unwrap_or_else(|| json!({})),
    };
    holds.push(record.clone());
    Ok(record)
}

pub(crate) async fn release<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: ReleaseReq,
) -> Result<ReleaseRes, HostError> {
    let caller_id = require_caller(caller, "release")?;
    require_non_empty(&req.session_id, "session_id")?;
    require_non_empty(&req.kind, "kind")?;
    require_non_empty(&req.id, "id")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut sess_v = get_session_holds(host, &req.session_id).await?;
        let Some(idx) = sess_v
            .value
            .holds
            .iter()
            .position(|h| h.kind == req.kind && h.id == req.id)
        else {
            return Ok(ReleaseRes { released: false });
        };
        check_owner(caller_id, &sess_v.value.holds[idx])?;
        sess_v.value.holds.remove(idx);
        let op = put_op(NS_SESS, sess_key(&req.session_id), &sess_v.value, Some(sess_v.version))?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => return Ok(ReleaseRes { released: true }),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("release"))
}

pub(crate) async fn progress<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: ProgressReq,
) -> Result<ProgressRes, HostError> {
    let caller_id = require_caller(caller, "progress")?;
    require_non_empty(&req.session_id, "session_id")?;
    require_non_empty(&req.kind, "kind")?;
    require_non_empty(&req.id, "id")?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut sess_v = get_session_holds(host, &req.session_id).await?;
        let Some(existing) = sess_v
            .value
            .holds
            .iter_mut()
            .find(|h| h.kind == req.kind && h.id == req.id)
        else {
            return Ok(ProgressRes {
                updated: false,
                last_progress_at_ms: 0,
            });
        };
        check_owner(caller_id, existing)?;
        let now = host.now_ms();
        existing.last_progress_at_ms = now;
        if let Some(label) = req.label.as_ref() {
            existing.label = label.clone();
        }
        let op = put_op(NS_SESS, sess_key(&req.session_id), &sess_v.value, Some(sess_v.version))?;
        match commit_batch(host, vec![op]).await {
            Ok(_) => {
                return Ok(ProgressRes {
                    updated: true,
                    last_progress_at_ms: now,
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("progress"))
}

pub(crate) async fn list<H: Host + ?Sized>(
    host: &H,
    req: ListReq,
) -> Result<ListRes, HostError> {
    require_non_empty(&req.session_id, "session_id")?;
    let sess_v = get_session_holds(host, &req.session_id).await?;
    let mut holds: Vec<HoldRecord> = match req.kind.as_deref() {
        Some(kind) => sess_v
            .value
            .holds
            .into_iter()
            .filter(|h| h.kind == kind)
            .collect(),
        None => sess_v.value.holds,
    };
    sort_holds(&mut holds);
    Ok(ListRes { holds })
}

pub(crate) async fn transfer<H: Host + ?Sized>(
    host: &H,
    req: TransferReq,
) -> Result<TransferRes, HostError> {
    require_non_empty(&req.from_session_id, "from_session_id")?;
    require_non_empty(&req.to_session_id, "to_session_id")?;
    if req.from_session_id == req.to_session_id {
        return Ok(TransferRes {
            transferred: Vec::new(),
        });
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        match try_transfer(host, &req).await {
            Ok(transferred) => {
                if !transferred.is_empty() {
                    emit_transferred(host, &req, &transferred).await;
                }
                return Ok(TransferRes { transferred });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("transfer"))
}

async fn try_transfer<H: Host + ?Sized>(
    host: &H,
    req: &TransferReq,
) -> Result<Vec<HoldRecord>, HostError> {
    let mut from_v = get_session_holds(host, &req.from_session_id).await?;
    let (mut matching, remaining) = partition_holds(from_v.value.holds, req.kinds.as_deref());
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    sort_holds(&mut matching);
    run_transfer_veto_hook(host, req, &matching).await?;
    let mut to_v = get_session_holds(host, &req.to_session_id).await?;
    let now = host.now_ms();
    let mut transferred = Vec::with_capacity(matching.len());
    for mut hold in matching {
        hold.session_id = req.to_session_id.clone();
        hold.last_progress_at_ms = now;
        merge_transferred_hold(&mut to_v.value.holds, hold.clone());
        transferred.push(hold);
    }
    from_v.value.holds = remaining;
    let ops = vec![
        put_op(NS_SESS, sess_key(&req.from_session_id), &from_v.value, Some(from_v.version))?,
        put_op(NS_SESS, sess_key(&req.to_session_id), &to_v.value, Some(to_v.version))?,
    ];
    commit_batch(host, ops).await?;
    Ok(transferred)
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

fn partition_holds(
    holds: Vec<HoldRecord>,
    kinds: Option<&[String]>,
) -> (Vec<HoldRecord>, Vec<HoldRecord>) {
    match kinds {
        None => (holds, Vec::new()),
        Some(filter) => holds
            .into_iter()
            .partition(|h| filter.iter().any(|k| k == &h.kind)),
    }
}

fn merge_transferred_hold(target: &mut Vec<HoldRecord>, hold: HoldRecord) {
    if let Some(existing) = target
        .iter_mut()
        .find(|h| h.kind == hold.kind && h.id == hold.id)
    {
        *existing = hold;
    } else {
        target.push(hold);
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
