use std::collections::BTreeSet;

use dyna_compute_hosts_contracts::ListComputeHostsRes;
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::json;

use crate::api::{self, BoxRecord};
use crate::host::{Gate, Host, HostError, call_json, call_void};
use crate::launch::{self, BoxState};
use crate::manifest::{
    BOX_KEY_PREFIX, ID, INSTANCE_ID_KEY, NAMESPACE, SWEEP_INTERVAL_MS, SWEEP_TIMER_ID, TOPIC_SWEEP,
};
use crate::podman;
use crate::store;

pub(crate) async fn ensure_instance_id<H: Host>(host: &H, gate: &Gate) -> Result<String, HostError> {
    if let Some(existing) = store::get::<_, String>(host, NAMESPACE, INSTANCE_ID_KEY).await?
        && !existing.trim().is_empty()
    {
        return Ok(existing);
    }
    let raw = podman::generate_token(host).await?;
    let candidate = format!("inst-{}", &raw[..16.min(raw.len())]);
    let _hold = gate.hold().await;
    if let Some(existing) = store::get::<_, String>(host, NAMESPACE, INSTANCE_ID_KEY).await?
        && !existing.trim().is_empty()
    {
        return Ok(existing);
    }
    store::put(host, NAMESPACE, INSTANCE_ID_KEY, &candidate).await?;
    Ok(candidate)
}

pub(crate) async fn schedule_sweep<H: Host>(host: &H) {
    let req = ScheduleTimerReq {
        timer_id: Some(SWEEP_TIMER_ID.to_owned()),
        delay_ms: SWEEP_INTERVAL_MS,
        topic: TOPIC_SWEEP.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) async fn cancel_sweep<H: Host>(host: &H) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}

pub(crate) async fn on_event<H: Host>(host: &H, gate: &Gate, topic: &str) {
    if topic == TOPIC_SWEEP {
        let _ = sweep_orphans(host, gate).await;
        schedule_sweep(host).await;
    }
}

pub(crate) async fn sweep_orphans<H: Host>(host: &H, gate: &Gate) -> Vec<(String, String)> {
    let Ok(Some(owner_id)) = store::get::<_, String>(host, NAMESPACE, INSTANCE_ID_KEY).await else {
        return Vec::new();
    };
    if owner_id.trim().is_empty() {
        return Vec::new();
    }
    let Ok(hosts_res) = call_json::<_, _, ListComputeHostsRes>(
        host,
        dyna_compute_hosts_contracts::COMPUTE_HOSTS,
        "list",
        &json!({}),
    )
    .await
    else {
        return Vec::new();
    };
    let listed = list_containers(host, hosts_res, &owner_id).await;
    let Ok(records) = store::list::<_, BoxRecord>(host, NAMESPACE, BOX_KEY_PREFIX).await else {
        return Vec::new();
    };
    let (known_sessions, known_containers) = known_boxes(&records);
    let mut removed = Vec::new();
    for (host_id, containers) in listed {
        let present: BTreeSet<&str> = containers
            .iter()
            .filter(|c| c.owner_id == owner_id)
            .map(|c| c.container_name.as_str())
            .collect();
        launch::reconcile_launching_records(host, gate, &host_id, &records, &present).await;
        renew_live_records(host, &host_id, &records, &present).await;
        for item in containers {
            if item.owner_id != owner_id {
                continue;
            }
            let is_known = known_containers
                .contains(&(host_id.clone(), item.container_name.clone()))
                || (!item.session_id.is_empty() && known_sessions.contains(&item.session_id));
            if is_known {
                continue;
            }
            if podman::force_remove(host, &host_id, &item.container_name)
                .await
                .is_ok()
            {
                host.log(
                    "info",
                    &format!(
                        "reclaimed orphan box {} (owner={}, session={}) on host {host_id}",
                        item.container_name, owner_id, item.session_id
                    ),
                );
                removed.push((host_id.clone(), item.container_name));
            }
        }
    }
    removed
}

async fn renew_live_records<H: Host>(
    host: &H,
    host_id: &str,
    records: &[(String, BoxRecord)],
    present: &BTreeSet<&str>,
) {
    for (_, rec) in records {
        if rec.host_id == host_id
            && rec.state == BoxState::Ready
            && present.contains(rec.container_name.as_str())
        {
            api::renew_reservation(host, rec).await;
        }
    }
}

async fn list_containers<H: Host>(
    host: &H,
    hosts: ListComputeHostsRes,
    owner_id: &str,
) -> Vec<(String, Vec<podman::LabelledBox>)> {
    let mut listed = Vec::new();
    for compute_host in hosts.hosts {
        if let Ok(containers) = podman::list_owned_boxes(host, &compute_host.id, owner_id).await {
            listed.push((compute_host.id, containers));
        }
    }
    listed
}

fn known_boxes(records: &[(String, BoxRecord)]) -> (BTreeSet<String>, BTreeSet<(String, String)>) {
    let sessions = records
        .iter()
        .map(|(_, rec)| rec.session_id.clone())
        .collect();
    let containers = records
        .iter()
        .map(|(_, rec)| (rec.host_id.clone(), rec.container_name.clone()))
        .collect();
    (sessions, containers)
}
