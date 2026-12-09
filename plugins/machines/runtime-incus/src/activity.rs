use crate::host::Host;

pub(crate) enum Activity {
    Preparing,
    Started,
    Stopped,
    StoppedIdle,
    Replaced,
}

pub(crate) async fn record_start<H: Host>(host: &H, session_id: &str, started: bool) {
    if started {
        append(host, session_id, Activity::Started).await;
    }
}

pub(crate) async fn publish_start<H: Host>(host: &H, session_id: &str, started: bool) {
    if started {
        publish(host, session_id, &Activity::Started).await;
    }
}

#[cfg(feature = "native")]
pub(crate) async fn append<H: Host>(host: &H, session_id: &str, activity: Activity) {
    use nacho_contracts::services::SESSION;
    use nacho_contracts::session::{AppendEventReq, GetSessionReq, GetSessionRes};
    use serde_json::json;

    use crate::host::{call_json, call_void};

    let req = GetSessionReq {
        id: session_id.to_owned(),
    };
    let session: Result<GetSessionRes, _> = call_json(host, SESSION, "get_session", &req).await;
    if !session.is_ok_and(|res| res.session.is_some_and(|session| session.id == session_id)) {
        return;
    }
    let text = match activity {
        Activity::Preparing => "Preparing box",
        Activity::Started => "Box started",
        Activity::Stopped => "Box stopped",
        Activity::StoppedIdle => "Box stopped · idle",
        Activity::Replaced => "Box replaced",
    };
    let req = AppendEventReq {
        session_id: session_id.to_owned(),
        kind: "activity".to_owned(),
        payload: json!({ "text": text }),
    };
    let _ = call_void(host, SESSION, "append_event", &req).await;
}

#[cfg(feature = "native")]
pub(crate) async fn publish<H: Host>(host: &H, session_id: &str, activity: &Activity) {
    use dyna_machines_contracts::{BoxLifecycle, BoxLifecycleEvent, TOPIC_BOX_LIFECYCLE};

    let change = match activity {
        Activity::Started => BoxLifecycle::Started,
        Activity::Stopped | Activity::StoppedIdle => BoxLifecycle::Stopped,
        Activity::Preparing | Activity::Replaced => return,
    };
    let event = BoxLifecycleEvent {
        session_id: session_id.to_owned(),
        change,
    };
    if let Ok(data) = crate::host::encode(&event) {
        let _ = host.emit(TOPIC_BOX_LIFECYCLE, data).await;
    }
}

#[cfg(not(feature = "native"))]
pub(crate) async fn append<H: Host>(_host: &H, _session_id: &str, _activity: Activity) {}

#[cfg(not(feature = "native"))]
pub(crate) async fn publish<H: Host>(_host: &H, _session_id: &str, _activity: &Activity) {}
