use dyna_session_contracts::{
    DeliverReq, DeliverRes, InterruptPendingReq, InterruptPendingRes, METHOD_DELIVER,
    METHOD_INTERRUPT_PENDING, SESSION_INBOX, UNBOUNDED_TURN_MAX_STEPS,
};
use nacho_contracts::agent::{RunTurnReq, SteerReq, SteerRes};
use nacho_contracts::providers::ResolveModelRes;
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::tools::{TurnStatusReq, TurnStatusRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::DEDUPE_NS;

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        METHOD_DELIVER => encode(&deliver(host, decode(input)?).await?),
        METHOD_INTERRUPT_PENDING => {
            let _: InterruptPendingReq = decode(input)?;
            encode(&InterruptPendingRes {
                pending: false,
                reason: None,
            })
        }
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SESSION_INBOX}.{method}"),
        )),
    }
}

async fn deliver<H: Host + ?Sized>(host: &H, req: DeliverReq) -> Result<DeliverRes, HostError> {
    let session_id = req.session_id.trim();
    if req.text.trim().is_empty() {
        return Err(HostError::new(
            "invalid_input",
            "session_id and text are required",
        ));
    }
    if session_id.is_empty() {
        if req
            .scope_id
            .as_deref()
            .is_some_and(|scope| !scope.trim().is_empty())
        {
            return Ok(DeliverRes {
                delivered: false,
                woke: false,
            });
        }
        return Err(HostError::new(
            "invalid_input",
            "session_id and text are required",
        ));
    }
    let dedupe_key = req
        .dedupe_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| format!("{session_id}:{k}"));
    if let Some(key) = &dedupe_key {
        if has_dedupe(host, key).await? {
            return Ok(DeliverRes {
                delivered: false,
                woke: false,
            });
        }
        put_dedupe(host, key).await?;
    }
    let outcome = deliver_inner(host, session_id, &req).await;
    if let Err(err) = outcome {
        if let Some(key) = &dedupe_key {
            let _ = del_dedupe(host, key).await;
        }
        return Err(err);
    }
    outcome
}

async fn deliver_inner<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    req: &DeliverReq,
) -> Result<DeliverRes, HostError> {
    let status: TurnStatusRes = call_json(
        host,
        services::RUNTIMES,
        "turn_status",
        &TurnStatusReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    if status.running {
        let steer_res: Result<SteerRes, HostError> = call_json(
            host,
            services::RUNTIMES,
            "steer",
            &SteerReq {
                session_id: session_id.to_owned(),
                content: req.text.clone(),
                images: Vec::new(),
                attachments: req.attachments.clone(),
                visible: true,
            },
        )
        .await;
        if matches!(steer_res, Ok(res) if res.queued > 0) {
            return Ok(DeliverRes {
                delivered: true,
                woke: true,
            });
        }
    }
    if !req.wake {
        return append_silent_notice(host, session_id, req).await;
    }
    wake_idle(host, session_id, &req.text, req.attachments.clone()).await
}

async fn append_silent_notice<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    req: &DeliverReq,
) -> Result<DeliverRes, HostError> {
    let _ = host
        .call(
            services::SESSION,
            "append_event",
            encode(&AppendEventReq {
                session_id: session_id.to_owned(),
                kind: "notice".to_owned(),
                payload: json!({ "kind": req.kind, "text": req.text }),
            })?,
        )
        .await?;
    Ok(DeliverRes {
        delivered: true,
        woke: false,
    })
}

async fn wake_idle<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
    attachments: Vec<dyna_session_contracts::AttachmentRef>,
) -> Result<DeliverRes, HostError> {
    let resolved: ResolveModelRes =
        call_json(host, services::PROVIDERS, "resolve_model", &json!({})).await?;
    if !resolved.ready {
        return Err(HostError::new(
            "model_not_ready",
            "active model provider is not ready",
        ));
    }
    host.spawn_turn(RunTurnReq {
        session_id: session_id.to_owned(),
        prompt: text.to_owned(),
        images: Vec::new(),
        attachments,
        model_config: resolved.config,
        max_steps: UNBOUNDED_TURN_MAX_STEPS,
        step_budget: None,
        supports_vision: Some(resolved.supports_vision),
        context_window: resolved.context_window,
        expected_runtime_id: None,
    });
    Ok(DeliverRes {
        delivered: true,
        woke: true,
    })
}

async fn has_dedupe<H: Host + ?Sized>(host: &H, key: &str) -> Result<bool, HostError> {
    let res: KvGetRes = call_json(
        host,
        services::STORAGE,
        "kv_get",
        &KvGetReq {
            namespace: DEDUPE_NS.to_owned(),
            key: key.to_owned(),
        },
    )
    .await?;
    Ok(matches!(res.value, Some(val) if !val.is_null()))
}

async fn put_dedupe<H: Host + ?Sized>(host: &H, key: &str) -> Result<(), HostError> {
    let _ = host
        .call(
            services::STORAGE,
            "kv_put",
            encode(&KvPutReq {
                namespace: DEDUPE_NS.to_owned(),
                key: key.to_owned(),
                value: Value::Bool(true),
            })?,
        )
        .await?;
    Ok(())
}

async fn del_dedupe<H: Host + ?Sized>(host: &H, key: &str) -> Result<(), HostError> {
    let _ = host
        .call(
            services::STORAGE,
            "kv_delete",
            encode(&KvDeleteReq {
                namespace: DEDUPE_NS.to_owned(),
                key: key.to_owned(),
            })?,
        )
        .await?;
    Ok(())
}
