use dyna_accounts_contracts::{
    ROUTING_SNAPSHOT, RoutingSnapshotReq, RoutingSnapshotRes, UNREGISTER_PLUGIN,
    UnregisterPluginReq,
};
use dyna_provider_pool::{SERVICE_NAME, handoff::PendingHandoffRes};
use nacho_contracts::agent::{LoopCheckpoint, LoopPhase};
use nacho_contracts::session::CheckpointSaveReq;

use super::*;

#[tokio::test]
async fn managed_cli_timed_refusal_keeps_the_checkpoint_account() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    for provider in ["antigravity", "mistral-vibe"] {
        let pinned = format!("{provider}-original");
        let alternative = format!("{provider}-alternative");
        upsert_account(&host, &pinned, provider).await;
        upsert_account(&host, &alternative, provider).await;
        let mut pre = emit_pre_turn(&host, provider, "fixture").await;
        assert_eq!(
            pre.external_loop_service.as_deref(),
            Some(dyna_acp_providers::SERVICE)
        );
        assert!(pre.model_config.account_id.is_some());
        save_checkpoint_pin(&host, &mut pre, &pinned).await;
        pre.model_config.account_id = Some(alternative.clone());
        pre.external_loop_service = None;
        pre = emit(&host, &pre).await;
        assert_eq!(
            pre.model_config.account_id.as_deref(),
            Some(pinned.as_str())
        );
        assert_eq!(
            pre.external_loop_service.as_deref(),
            Some(dyna_acp_providers::SERVICE)
        );
        assert!(pre.abort_reason.is_none());
        record_fixture_refusal(&host, &pre, &pinned).await;
        assert_limited(&host, &pre, &pinned, &alternative).await;
        pre.turn_id += 1;
        pre.external_loop_service = None;
        pre.model_config.account_id = None;
        let denied = emit(&host, &pre).await;
        let reason = denied.abort_reason.unwrap();
        assert!(reason.contains(&pinned) && reason.contains("is limited"));
        assert!(reason.contains("Settings > Accounts"));
        assert_eq!(denied.external_loop_service, None);
    }
    host.shutdown().await;
}

#[tokio::test]
async fn managed_cli_without_its_registration_cannot_start_a_turn() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let provider = "antigravity";
    upsert_account(&host, "original", provider).await;
    upsert_account(&host, "alternate", provider).await;
    let mut pre = emit_pre_turn(&host, provider, "fixture").await;
    save_checkpoint_pin(&host, &mut pre, "original").await;
    host.kernel
        .call_service(
            ACCOUNTS_SERVICE,
            UNREGISTER_PLUGIN,
            Payload::json(&UnregisterPluginReq {
                plugin_id: dyna_acp_providers::ID.to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    for explicit in [None, Some("original".to_owned())] {
        pre.model_config.account_id = explicit;
        pre.external_loop_service = None;
        let denied = emit(&host, &pre).await;
        assert_eq!(denied.external_loop_service, None);
        let reason = denied.abort_reason.unwrap();
        assert!(reason.contains("Antigravity") && reason.contains("Settings > Accounts"));
    }
    host.shutdown().await;
}

async fn save_checkpoint_pin(host: &DynachoHost, pre: &mut PreTurnPayload, pinned: &str) {
    pre.model_config.account_id = Some(pinned.to_owned());
    let checkpoint = LoopCheckpoint {
        session_id: pre.session_id.clone(),
        turn_id: pre.turn_id,
        step: 0,
        max_steps: 10,
        phase: LoopPhase::Idle,
        messages: Vec::new(),
        drop_on_compaction_indices: Vec::new(),
        model_config: pre.model_config.clone(),
        supports_vision: None,
        context_window: None,
        prompt_usage: None,
    };
    let req = CheckpointSaveReq {
        session_id: pre.session_id.clone(),
        checkpoint: serde_json::to_value(&checkpoint).unwrap(),
    };
    host.kernel
        .call_service(
            services::SESSION,
            "save_checkpoint",
            Payload::json(&req).unwrap(),
        )
        .await
        .unwrap();
    pre.turn_id += 1;
}

async fn emit(host: &DynachoHost, pre: &PreTurnPayload) -> PreTurnPayload {
    host.kernel
        .emit(topics::AGENT_PRE_TURN, Payload::json(pre).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn record_fixture_refusal(host: &DynachoHost, pre: &PreTurnPayload, account: &str) {
    let done = json!({
        "session_id": &pre.session_id,
        "turn_id": pre.turn_id,
        "account_id": account,
        "error_code": "rate_limited",
        "error": "Fixture quota reached (retry_after_secs=363240)"
    });
    host.kernel
        .emit(topics::AGENT_DONE, Payload::json(&done).unwrap())
        .await
        .unwrap();
}

async fn assert_limited(host: &DynachoHost, pre: &PreTurnPayload, pinned: &str, alternative: &str) {
    let req = RoutingSnapshotReq {
        provider_id: pre.model_config.provider.clone(),
        model: pre.model_config.model.clone(),
    };
    let snapshot: RoutingSnapshotRes = host
        .kernel
        .call_service(
            ACCOUNTS_SERVICE,
            ROUTING_SNAPSHOT,
            Payload::json(&req).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(snapshot.accounts.len(), 2);
    let limited = snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == pinned)
        .unwrap();
    assert_eq!(limited.state, "spent");
    assert!(limited.deadline.is_some());
    let eligible = snapshot
        .accounts
        .iter()
        .find(|a| a.account_id == alternative)
        .unwrap();
    assert!(eligible.rank.is_some());
    let pending: PendingHandoffRes = host
        .kernel
        .call_service(
            SERVICE_NAME,
            "pending_handoff",
            Payload::json(&json!({
                "session_id": &pre.session_id,
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(pending.pending.is_none());
}
