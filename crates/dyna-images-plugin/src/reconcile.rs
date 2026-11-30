use std::collections::{BTreeMap, BTreeSet};

use dyna_images_core::{
    HostBuildRecord, ImageMeta, def_key, host_build_key, resolve_image_tag,
};
use nacho_contracts::compute_hosts::{ComputeHost, ListComputeHostsRes};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::build::{self, BuildReq};
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{ID, RECONCILE_INTERVAL_MS, RECONCILE_TIMER_ID, TOPIC_RECONCILE};
use crate::store;

const RETRY_COOLDOWN_SECS: u64 = 300;

pub(crate) async fn schedule_reconcile<H: Host + ?Sized>(host: &H, delay_ms: u64) {
    let req = ScheduleTimerReq {
        timer_id: Some(RECONCILE_TIMER_ID.to_owned()),
        delay_ms,
        topic: TOPIC_RECONCILE.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) async fn cancel_timers<H: Host + ?Sized>(host: &H) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}

pub(crate) async fn on_event<H: Host + ?Sized>(host: &H, topic: &str) -> Result<(), HostError> {
    if topic == topics::COMPUTE_HOSTS_UPDATED {
        reconcile_all(host).await?;
    } else if topic == TOPIC_RECONCILE {
        let _ = reconcile_all(host).await;
        schedule_reconcile(host, RECONCILE_INTERVAL_MS).await;
    }
    Ok(())
}

struct ReconcileSnapshot<'a> {
    defs: &'a BTreeMap<String, ImageMeta>,
    builds: &'a BTreeMap<String, HostBuildRecord>,
    now_secs: u64,
}

pub(crate) async fn reconcile_all<H: Host + ?Sized>(host: &H) -> Result<(), HostError> {
    let hosts = reachable_hosts(host).await?;
    if hosts.is_empty() {
        return Ok(());
    }
    let reachable_ids: BTreeSet<&str> = hosts.iter().map(|h| h.id.as_str()).collect();
    let (defs, _) = store::load_defs(host).await?;
    if defs.is_empty() {
        return Ok(());
    }
    let (builds, _) = store::load_builds(host).await?;
    let snap = ReconcileSnapshot {
        defs: &defs,
        builds: &builds,
        now_secs: host.now_secs(),
    };
    let pending = store::take_pending(host).await.unwrap_or_default();
    let mut attempted = BTreeSet::new();
    for target in pending {
        if !reachable_ids.contains(target.host_id.as_str()) {
            continue;
        }
        let Some(meta) = defs.get(&def_key(&target.scope, &target.name)) else {
            continue;
        };
        let tuple = (target.host_id.clone(), target.scope.clone(), target.name.clone());
        if attempted.insert(tuple) {
            maybe_build(host, &snap, &target.host_id, meta).await;
        }
    }
    for meta in ordered_defs(&defs) {
        for compute_host in &hosts {
            let tuple = (compute_host.id.clone(), meta.scope.clone(), meta.name.clone());
            if attempted.insert(tuple) {
                maybe_build(host, &snap, &compute_host.id, meta).await;
            }
        }
    }
    Ok(())
}

async fn reachable_hosts<H: Host + ?Sized>(host: &H) -> Result<Vec<ComputeHost>, HostError> {
    let res: ListComputeHostsRes =
        call_json(host, services::COMPUTE_HOSTS, "list", &Value::Null).await?;
    Ok(res.hosts.into_iter().filter(|h| h.reachable).collect())
}

fn ordered_defs(defs: &BTreeMap<String, ImageMeta>) -> Vec<&ImageMeta> {
    let mut list: Vec<&ImageMeta> = defs.values().collect();
    list.sort_by(|a, b| {
        a.base
            .is_some()
            .cmp(&b.base.is_some())
            .then_with(|| a.scope.cmp(&b.scope))
            .then_with(|| a.name.cmp(&b.name))
    });
    list
}

async fn maybe_build<H: Host + ?Sized>(
    host: &H,
    snap: &ReconcileSnapshot<'_>,
    host_id: &str,
    meta: &ImageMeta,
) {
    let Ok(wanted_tag) = resolve_image_tag(snap.defs, meta) else {
        return;
    };
    let key = host_build_key(host_id, &meta.scope, &meta.name);
    if let Some(rec) = snap.builds.get(&key)
        && rec.tag == wanted_tag
    {
        if rec.last_error.is_none() {
            return;
        }
        if snap.now_secs.saturating_sub(rec.built_at_secs) < RETRY_COOLDOWN_SECS {
            return;
        }
    }
    let req = BuildReq {
        name: meta.name.clone(),
        scope: Some(meta.scope.clone()),
        host_id: host_id.to_owned(),
        timeout_ms: None,
    };
    let _ = build::build_on_host(host, req).await;
}
