use std::collections::{BTreeMap, BTreeSet};

use dyna_compute_hosts_contracts::HostReservation;
use serde::{Deserialize, Serialize};

use crate::api::BoxRecord;
use crate::host::{Gate, Host, HostError};
use crate::manifest::{BOX_KEY_PREFIX, NAMESPACE};
use crate::store;

const LAUNCHING_GRACE_MS: u64 = 600_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BoxState {
    Launching,
    #[default]
    Ready,
}

pub(crate) struct LaunchPlan {
    pub session_id: String,
    pub reservation: HostReservation,
    pub ssh_target: Option<String>,
    pub name: String,
    pub owner_id: String,
    pub token: String,
}

pub(crate) async fn write_ahead_launching<H: Host>(
    host: &H,
    gate: &Gate,
    plan: &LaunchPlan,
) -> Result<(), HostError> {
    let reservation = &plan.reservation;
    let launching = BoxRecord {
        session_id: plan.session_id.clone(),
        host_id: reservation.host_id.clone(),
        ssh_target: plan.ssh_target.clone(),
        container_name: plan.name.clone(),
        volume_name: plan.name.clone(),
        reservation_id: reservation.reservation_id.clone(),
        token: plan.token.clone(),
        remote_port: 0,
        local_port: 0,
        ctl_socket: None,
        proxy_local_port: None,
        proxy_remote_port: None,
        extra_forwards: BTreeMap::new(),
        workspace_bound: false,
        state: BoxState::Launching,
        launched_at_ms: host.now_ms(),
        shipped: BTreeMap::new(),
    };
    let key = box_key(&plan.session_id);
    let _hold = gate.hold().await;
    if store::get::<_, BoxRecord>(host, NAMESPACE, &key)
        .await?
        .is_some()
    {
        return Err(HostError::new(
            "box_launch_conflict",
            format!("box record for session {} already exists", plan.session_id),
        ));
    }
    store::put(host, NAMESPACE, &key, &launching).await
}

pub(crate) async fn refresh_launching<H: Host>(
    host: &H,
    gate: &Gate,
    session_id: &str,
) -> Result<(), HostError> {
    let key = box_key(session_id);
    let _hold = gate.hold().await;
    let Some(mut record) = store::get::<_, BoxRecord>(host, NAMESPACE, &key).await? else {
        return Ok(());
    };
    if record.state != BoxState::Launching {
        return Ok(());
    }
    record.launched_at_ms = host.now_ms();
    store::put(host, NAMESPACE, &key, &record).await
}

pub(crate) async fn clear_launching<H: Host>(host: &H, gate: &Gate, session_id: &str) {
    let key = box_key(session_id);
    let _hold = gate.hold().await;
    let Ok(Some(record)) = store::get::<_, BoxRecord>(host, NAMESPACE, &key).await else {
        return;
    };
    if record.state == BoxState::Launching {
        let _ = store::delete(host, NAMESPACE, &key).await;
    }
}

pub(crate) async fn reconcile_launching_records<H: Host>(
    host: &H,
    gate: &Gate,
    host_id: &str,
    records: &[(String, BoxRecord)],
    present: &BTreeSet<&str>,
) {
    for (key, rec) in records {
        if rec.host_id != host_id || !is_stale_launching(host, rec, present) {
            continue;
        }
        let current = {
            let _hold = gate.hold().await;
            let Ok(Some(current)) = store::get::<_, BoxRecord>(host, NAMESPACE, key).await else {
                continue;
            };
            if !is_stale_launching(host, &current, present)
                || store::delete(host, NAMESPACE, key).await.is_err()
            {
                continue;
            }
            current
        };
        host.log(
            "info",
            &format!(
                "cleared stale launching box record {} (session={}) on host {host_id}",
                current.container_name, current.session_id
            ),
        );
    }
}

fn is_stale_launching<H: Host>(host: &H, rec: &BoxRecord, present: &BTreeSet<&str>) -> bool {
    rec.state == BoxState::Launching
        && !present.contains(rec.container_name.as_str())
        && host.now_ms().saturating_sub(rec.launched_at_ms) > LAUNCHING_GRACE_MS
}

fn box_key(session_id: &str) -> String {
    format!("{BOX_KEY_PREFIX}{session_id}")
}
