use nacho_contracts::services;
use serde_json::json;

use crate::activity::{self, Activity};
use crate::api::{InstanceRecord, load_config, save_instance};
use crate::client;
use crate::host::{Gate, Host};
use crate::manifest::{
    ID, INSTANCE_KEY_PREFIX, NAMESPACE, SWEEP_INTERVAL_MS, SWEEP_TIMER_ID, TOPIC_SWEEP,
};
use crate::store;

pub(crate) async fn schedule_sweep<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TIMER,
            "schedule",
            json!({
                "id": SWEEP_TIMER_ID,
                "delay_ms": SWEEP_INTERVAL_MS,
                "topic": TOPIC_SWEEP,
                "payload": {},
                "owner_plugin_id": ID,
            }),
        )
        .await;
}

pub(crate) async fn cancel_sweep<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TIMER,
            "cancel",
            json!({ "id": SWEEP_TIMER_ID, "owner_plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn on_event<H: Host>(host: &H, gate: &Gate, topic: &str) {
    if topic != TOPIC_SWEEP {
        return;
    }
    let _ = sweep_idle(host, gate).await;
    schedule_sweep(host).await;
}

pub(crate) async fn sweep_idle<H: Host>(host: &H, gate: &Gate) -> u32 {
    let Ok(config) = load_config(host).await else {
        return 0;
    };
    if !config.is_configured() || config.idle_stop_secs == 0 {
        return 0;
    }
    let Ok(records) = store::list::<H, InstanceRecord>(host, NAMESPACE, INSTANCE_KEY_PREFIX).await
    else {
        return 0;
    };
    let now = host.now_ms();
    let threshold_ms = config.idle_stop_secs.saturating_mul(1000);
    let mut stopped = 0u32;
    for (_, mut record) in records {
        if !record.awake || now.saturating_sub(record.last_active_ms) < threshold_ms {
            continue;
        }
        if client::stop_instance(host, &config, &record.instance_name)
            .await
            .is_ok()
        {
            record.awake = false;
            if save_instance(host, gate, &record).await.is_ok() {
                activity::append(host, &record.session_id, Activity::StoppedIdle).await;
            }
            stopped = stopped.saturating_add(1);
            host.log(
                "info",
                &format!(
                    "stopped idle Incus instance {} (session={})",
                    record.instance_name, record.session_id
                ),
            );
        }
    }
    stopped
}
