use serde::{Deserialize, Serialize};

use crate::activity::{self, Activity};
use crate::api::{IncusRuntimeConfig, InstanceRecord, instance_key, load_config, load_instance};
use crate::client::{self, IncusInstance, instance_name_for_session};
use crate::compute::map_incus_status;
use crate::host::{Gate, Host, HostError};
use crate::manifest::NAMESPACE;
use crate::store;
use nacho_contracts::runtime::ComputeState;

const READY_PREFIX: &str = "ready:";

#[derive(Serialize, Deserialize)]
struct ReadyInstance {
    name: String,
    created_at: String,
}

impl ReadyInstance {
    fn matches(&self, name: &str, created_at: &str) -> bool {
        self.name == name && self.created_at == created_at
    }
}

pub(crate) async fn awake<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<(IncusRuntimeConfig, InstanceRecord)>, HostError> {
    let config = load_config(host).await?;
    let Some(record) = load_instance(host, session_id).await?.filter(|r| r.awake) else {
        return Ok(None);
    };
    let proof: Option<ReadyInstance> = store::get(host, NAMESPACE, &ready_key(session_id)).await?;
    if proof.is_some_and(|proof| proof.matches(&record.instance_name, &record.created_at)) {
        return Ok(Some((config, record)));
    }
    Ok(None)
}

pub(crate) async fn ensure<H: Host>(
    host: &H,
    gate: &Gate,
    session_id: &str,
) -> Result<(IncusRuntimeConfig, InstanceRecord), HostError> {
    let _hold = gate.hold().await;
    let config = load_config(host).await?;
    let record = ensure_workspace(host, &config, session_id).await?;
    Ok((config, record))
}

async fn ensure_workspace<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
) -> Result<InstanceRecord, HostError> {
    let key = ready_key(session_id);
    let saved: Option<ReadyInstance> = store::get(host, NAMESPACE, &key).await?;
    let previous = load_instance(host, session_id).await?;
    let name = instance_name_for_session(session_id);
    let remote = client::get_instance(host, config, &name).await?;
    if let Some(prepared) = saved
        .as_ref()
        .zip(remote.as_ref())
        .filter(|(proof, instance)| proof.matches(&name, &instance.created_at))
    {
        return reuse_prepared(host, config, session_id, prepared, previous).await;
    }

    if saved.is_some() {
        store::delete(host, NAMESPACE, &key).await?;
    }
    let started = remote.as_ref().is_none_or(needs_start);
    if started {
        activity::append(host, session_id, Activity::Preparing).await;
    }
    let proof = prepare_workspace(host, config, name, remote).await?;
    let record = record_activity(host, config, session_id, &proof, previous).await?;
    store::put(host, NAMESPACE, &key, &proof).await?;
    if started {
        activity::append(host, session_id, Activity::Started).await;
    }
    if saved.is_some_and(|old| !old.matches(&proof.name, &proof.created_at)) {
        activity::append(host, session_id, Activity::Replaced).await;
    }
    Ok(record)
}

async fn reuse_prepared<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    prepared: (&ReadyInstance, &IncusInstance),
    previous: Option<InstanceRecord>,
) -> Result<InstanceRecord, HostError> {
    let (proof, instance) = prepared;
    let started = needs_start(instance);
    if started {
        activity::append(host, session_id, Activity::Preparing).await;
        client::start_instance(host, config, &proof.name).await?;
    }
    let record = record_activity(host, config, session_id, proof, previous).await?;
    if started {
        activity::append(host, session_id, Activity::Started).await;
    }
    Ok(record)
}

pub(crate) async fn forget<H: Host>(host: &H, session_id: &str) -> Result<(), HostError> {
    store::delete(host, NAMESPACE, &ready_key(session_id)).await
}

pub(crate) async fn forget_all<H: Host>(host: &H) -> Result<(), HostError> {
    for (key, _) in store::list::<_, ReadyInstance>(host, NAMESPACE, READY_PREFIX).await? {
        store::delete(host, NAMESPACE, &key).await?;
    }
    Ok(())
}

fn ready_key(session_id: &str) -> String {
    format!("{READY_PREFIX}{session_id}")
}

async fn prepare_workspace<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: String,
    remote: Option<IncusInstance>,
) -> Result<ReadyInstance, HostError> {
    if let Some(instance) = &remote {
        start_if_sleeping(host, config, &name, instance).await?;
    } else {
        client::create_instance(host, config, &name).await?;
    }
    client::ensure_workspace_dir(host, config, &name).await?;
    let observed = match remote {
        Some(instance) => Some(instance),
        None => client::get_instance(host, config, &name).await?,
    };
    let created_at = observed
        .map(|i| i.created_at)
        .filter(|stamp| !stamp.is_empty() && stamp != "0001-01-01T00:00:00Z")
        .ok_or_else(|| {
            HostError::new(
                "incus_instance_identity",
                format!("Incus did not report a creation time for {name}"),
            )
        })?;
    Ok(ReadyInstance { name, created_at })
}

async fn start_if_sleeping<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
    instance: &IncusInstance,
) -> Result<(), HostError> {
    if needs_start(instance) {
        client::start_instance(host, config, name).await?;
    }
    Ok(())
}

fn needs_start(instance: &IncusInstance) -> bool {
    map_incus_status(&instance.status) == ComputeState::Sleeping
}

async fn record_activity<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    proof: &ReadyInstance,
    activity: Option<InstanceRecord>,
) -> Result<InstanceRecord, HostError> {
    let mut record = activity
        .filter(|r| r.instance_name == proof.name && r.created_at == proof.created_at)
        .unwrap_or_else(|| InstanceRecord {
            session_id: session_id.to_owned(),
            instance_name: proof.name.clone(),
            image: config
                .base_snapshot
                .clone()
                .unwrap_or_else(|| config.image.clone()),
            vm: config.vm,
            awake: true,
            last_active_ms: 0,
            created_at: proof.created_at.clone(),
        });
    record.awake = true;
    record.last_active_ms = host.now_ms();
    store::put(host, NAMESPACE, &instance_key(session_id), &record).await?;
    Ok(record)
}
