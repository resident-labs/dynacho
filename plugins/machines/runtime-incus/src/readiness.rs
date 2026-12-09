use serde::{Deserialize, Serialize};

use crate::activity::{self, Activity};
use crate::api::{IncusRuntimeConfig, InstanceRecord, instance_key, load_config, load_instance};
use crate::client::{self, IncusInstance, instance_name_for_session};
use crate::compute::map_incus_status;
use crate::host::{Gate, Host, HostError};
use crate::manifest::NAMESPACE;
use crate::store;
use nacho_contracts::compute::ComputeState;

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
    let (config, record, started) = {
        let _hold = gate.hold().await;
        let config = load_config(host).await?;
        let (record, started) = ensure_workspace(host, &config, session_id).await?;
        (config, record, started)
    };
    activity::publish_start(host, session_id, started).await;
    Ok((config, record))
}

async fn ensure_workspace<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
) -> Result<(InstanceRecord, bool), HostError> {
    let key = ready_key(session_id);
    let saved: Option<ReadyInstance> = store::get(host, NAMESPACE, &key).await?;
    let name = instance_name_for_session(session_id);
    let remote = client::get_instance(host, config, &name).await?;
    if let (Some(proof), Some(instance)) = (&saved, &remote)
        && proof.matches(&name, &instance.created_at)
    {
        return reuse_prepared(host, config, session_id, proof, instance).await;
    }

    if saved.is_some() {
        store::delete(host, NAMESPACE, &key).await?;
    }
    let (record, started) =
        prepare_unready_workspace(host, config, session_id, name, remote).await?;
    if saved.is_some_and(|old| !old.matches(&record.instance_name, &record.created_at)) {
        activity::append(host, session_id, Activity::Replaced).await;
    }
    Ok((record, started))
}

async fn reuse_prepared<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    proof: &ReadyInstance,
    instance: &IncusInstance,
) -> Result<(InstanceRecord, bool), HostError> {
    let started = needs_start(instance);
    if started {
        activity::append(host, session_id, Activity::Preparing).await;
        client::start_instance(host, config, &proof.name).await?;
    }
    let record = record_activity(host, config, session_id, proof).await?;
    activity::record_start(host, session_id, started).await;
    Ok((record, started))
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

async fn prepare_unready_workspace<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    name: String,
    remote: Option<IncusInstance>,
) -> Result<(InstanceRecord, bool), HostError> {
    let started = remote.as_ref().is_none_or(needs_start);
    if started {
        activity::append(host, session_id, Activity::Preparing).await;
    }
    let record = match remote {
        None => create_and_prepare(host, config, session_id, name).await?,
        Some(instance) => {
            if started {
                client::start_instance(host, config, &name).await?;
            }
            let proof = prepare_workspace(host, config, &name, Some(instance)).await?;
            let record = record_activity(host, config, session_id, &proof).await?;
            store::put(host, NAMESPACE, &ready_key(session_id), &proof).await?;
            record
        }
    };
    activity::record_start(host, session_id, started).await;
    Ok((record, started))
}

async fn create_and_prepare<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    name: String,
) -> Result<InstanceRecord, HostError> {
    client::create_instance(host, config, &name).await?;
    let preparation = async {
        let instance = client::get_instance(host, config, &name).await?;
        let proof = prepare_workspace(host, config, &name, instance).await?;
        store::put(host, NAMESPACE, &ready_key(session_id), &proof).await?;
        record_activity(host, config, session_id, &proof).await
    }
    .await;
    let Err(original) = preparation else {
        return preparation;
    };
    if let Err(cleanup) = rollback_creation(host, config, session_id, &name).await {
        host.log(
            "warn",
            &format!("Incus guest {name} rollback failed [{}]", cleanup.code),
        );
        return Err(HostError::new(
            original.code,
            format!(
                "{}; rollback of Incus guest {name} failed: {}",
                original.message, cleanup.message
            ),
        ));
    }
    Err(original)
}

async fn rollback_creation<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    name: &str,
) -> Result<(), HostError> {
    let forgotten = forget(host, session_id).await;
    let _ = client::stop_instance(host, config, name).await;
    client::delete_instance(host, config, name).await?;
    forgotten
}

async fn prepare_workspace<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    name: &str,
    observed: Option<IncusInstance>,
) -> Result<ReadyInstance, HostError> {
    let created_at = observed
        .filter(|instance| instance.has_identity(name))
        .map(|instance| instance.created_at)
        .ok_or_else(|| {
            HostError::new(
                "incus_instance_identity",
                format!("Incus did not report a valid identity for {name}"),
            )
        })?;
    client::ensure_workspace_dir(host, config, name).await?;
    Ok(ReadyInstance {
        name: name.to_owned(),
        created_at,
    })
}

fn needs_start(instance: &IncusInstance) -> bool {
    map_incus_status(&instance.status) == ComputeState::Sleeping
}

async fn record_activity<H: Host>(
    host: &H,
    config: &IncusRuntimeConfig,
    session_id: &str,
    proof: &ReadyInstance,
) -> Result<InstanceRecord, HostError> {
    let mut record = load_instance(host, session_id)
        .await?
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
