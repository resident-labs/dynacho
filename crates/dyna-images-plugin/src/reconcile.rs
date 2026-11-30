use std::collections::{BTreeMap, BTreeSet};

use dyna_images_core::{
    HostBuildRecord, ImageMeta, def_key, host_build_key, lookup_base_def, resolve_image_tag,
};
use dyna_compute_hosts_contracts::{ComputeHost, ListComputeHostsRes};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::build::{self, BuildReq};
use crate::host::{Gate, Host, HostError, call_json, call_void};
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

pub(crate) async fn on_event<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    topic: &str,
) -> Result<(), HostError> {
    if topic == dyna_compute_hosts_contracts::COMPUTE_HOSTS_UPDATED {
        reconcile_all(host, gate).await?;
    } else if topic == TOPIC_RECONCILE {
        let _ = reconcile_all(host, gate).await;
        schedule_reconcile(host, RECONCILE_INTERVAL_MS).await;
    }
    Ok(())
}

struct ReconcileSnapshot<'a> {
    gate: &'a Gate,
    defs: &'a BTreeMap<String, ImageMeta>,
    builds: &'a BTreeMap<String, HostBuildRecord>,
    now_secs: u64,
}

pub(crate) async fn reconcile_all<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
) -> Result<(), HostError> {
    let hosts = reachable_hosts(host).await?;
    if hosts.is_empty() {
        return Ok(());
    }
    let reachable_ids: BTreeSet<&str> = hosts.iter().map(|h| h.id.as_str()).collect();
    let defs = store::load_defs(host).await?;
    if defs.is_empty() {
        return Ok(());
    }
    let builds = store::load_builds(host).await?;
    let snap = ReconcileSnapshot {
        gate,
        defs: &defs,
        builds: &builds,
        now_secs: host.now_secs(),
    };
    let pending = store::take_pending(host, gate).await.unwrap_or_default();
    let mut attempted = BTreeSet::new();
    for target in pending {
        if !reachable_ids.contains(target.host_id.as_str()) {
            continue;
        }
        let Some(meta) = defs.get(&def_key(&target.scope, &target.name)) else {
            continue;
        };
        build_with_ancestors(host, &snap, &target.host_id, meta, &mut attempted).await;
    }
    for meta in ordered_defs(&defs) {
        for compute_host in &hosts {
            build_with_ancestors(host, &snap, &compute_host.id, meta, &mut attempted).await;
        }
    }
    Ok(())
}

async fn build_with_ancestors<H: Host + ?Sized>(
    host: &H,
    snap: &ReconcileSnapshot<'_>,
    host_id: &str,
    meta: &ImageMeta,
    attempted: &mut BTreeSet<(String, String, String)>,
) {
    for step in ancestor_chain(snap.defs, meta) {
        let tuple = (host_id.to_owned(), step.scope.clone(), step.name.clone());
        if attempted.insert(tuple) {
            maybe_build(host, snap.gate, snap, host_id, step).await;
        }
    }
}

fn ancestor_chain<'a>(
    defs: &'a BTreeMap<String, ImageMeta>,
    leaf: &'a ImageMeta,
) -> Vec<&'a ImageMeta> {
    let mut chain = Vec::new();
    let mut visited = BTreeSet::new();
    let mut current = Some(leaf);
    while let Some(meta) = current {
        let key = def_key(&meta.scope, &meta.name);
        if !visited.insert(key) {
            break;
        }
        chain.push(meta);
        current = meta
            .base
            .as_ref()
            .and_then(|base_ref| lookup_base_def(defs, &meta.scope, base_ref));
    }
    chain.reverse();
    chain
}

async fn reachable_hosts<H: Host + ?Sized>(host: &H) -> Result<Vec<ComputeHost>, HostError> {
    let res: ListComputeHostsRes =
        call_json(host, dyna_compute_hosts_contracts::COMPUTE_HOSTS, "list", &Value::Null).await?;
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
    gate: &Gate,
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
    let _ = build::build_on_host(host, gate, req).await;
}
