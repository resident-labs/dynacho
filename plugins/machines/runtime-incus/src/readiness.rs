use serde::{Deserialize, Serialize};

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
    gate: &Gate,
    session_id: &str,
) -> Result<Option<(IncusRuntimeConfig, InstanceRecord)>, HostError> {
    let _hold = gate.hold().await;
    let Some(record) = load_instance(host, session_id).await?.filter(|r| r.awake) else {
        return Ok(None);
    };
    let proof: Option<ReadyInstance> = store::get(host, NAMESPACE, &ready_key(session_id)).await?;
    if proof.is_some_and(|proof| proof.matches(&record.instance_name, &record.created_at)) {
        return Ok(Some((load_config(host).await?, record)));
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
    let activity = load_instance(host, session_id).await?;
    let name = instance_name_for_session(session_id);
    let remote = client::get_instance(host, config, &name).await?;
    if let (Some(proof), Some(instance)) = (&saved, &remote)
        && proof.matches(&name, &instance.created_at)
    {
        start_if_sleeping(host, config, &name, instance).await?;
        return record_activity(host, config, session_id, proof, activity).await;
    }

    if saved.is_some() {
        store::delete(host, NAMESPACE, &key).await?;
    }
    let proof = prepare_workspace(host, config, name, remote).await?;
    let record = record_activity(host, config, session_id, &proof, activity).await?;
    store::put(host, NAMESPACE, &key, &proof).await?;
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
    if map_incus_status(&instance.status) == ComputeState::Sleeping {
        client::start_instance(host, config, name).await?;
    }
    Ok(())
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
