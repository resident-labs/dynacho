use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nacho_contracts::agent::{ClearRes, LoopPhase, SteerRes, TurnRes};
use serde_json::json;

use super::*;
use crate::api;

fn run_turn_input(sid: &str, profile: &str, prompt: &str) -> Value {
    json!({
        "session_id": sid,
        "prompt": prompt,
        "images": [],
        "model_config": { "provider": PROFILES_SERVICE, "model": profile },
        "max_steps": 12,
    })
}

#[tokio::test]
async fn run_turn_projects_acp_updates_into_session_events_and_returns_turn_res() {
    let host = FakeHost::new();
    host.set_profile("neon", "fake-agy", "fake-model");
    seed_account(&host, "acct_1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    log.prompt_outcomes.lock().unwrap().push_back(Ok(vec![
        json!({"update":{"sessionUpdate":"agent_thought_chunk","content":{"text":"plan"}}}),
        json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"mcp_box_read_file","rawInput":{"path":"a.rs"}}}),
        json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","rawOutput":"ok"}}),
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"hello "}}}),
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"world"}}}),
        json!({"update":{"sessionUpdate":"usage_update","inputTokens":100,"cachedReadTokens":50,"outputTokens":20}}),
    ]));
    let state = test_state("turn", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let res: TurnRes = decode(
        api::dispatch(&state, &host, "run_turn", run_turn_input("ses_1", "neon", "hi"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(res.phase, LoopPhase::Completed { answer: "hello world".to_owned() });
    assert_eq!(res.steps_executed, 1);

    let kinds: Vec<String> = host
        .session_events
        .lock()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        kinds,
        [
            "agent.thinking",
            "agent.tool_call",
            "agent.tool_result",
            "agent.delta",
            "agent.delta",
            "agent.done",
        ]
    );
    let done = host.session_events.lock().unwrap().last().unwrap().clone();
    assert_eq!(done["payload"]["usage"]["input_tokens"], 150);
    assert_eq!(done["payload"]["usage"]["output_tokens"], 20);
}

#[tokio::test]
async fn request_permission_allows_box_and_dyna_mcp_and_rejects_builtins() {
    let allow_box = crate::acp::permission_decision(&json!({
        "toolCall": { "name": "mcp_box_read_file" },
        "options": [
            { "optionId": "allow_once", "kind": "allow_once" },
            { "optionId": "reject_once", "kind": "reject_once" }
        ]
    }));
    assert_eq!(allow_box["outcome"]["optionId"], "allow_once");

    let allow_dyna = crate::acp::permission_decision(&json!({
        "toolCall": { "name": "call_mcp_tool", "rawInput": { "ServerName": "dyna" } },
        "options": [
            { "optionId": "allow_once", "kind": "allow_once" },
            { "optionId": "reject_once", "kind": "reject_once" }
        ]
    }));
    assert_eq!(allow_dyna["outcome"]["optionId"], "allow_once");

    let deny_builtin = crate::acp::permission_decision(&json!({
        "toolCall": { "name": "run_command" },
        "options": [
            { "optionId": "allow_once", "kind": "allow_once" },
            { "optionId": "reject_once", "kind": "reject_once" }
        ]
    }));
    assert_eq!(deny_builtin["outcome"]["optionId"], "reject_once");

    for spoofed in [
        json!({ "name": "run_command", "title": "mcp_box_read_file" }),
        json!({ "name": "read_file", "title": "box/read_file" }),
        json!({ "name": "run_command", "rawInput": { "server": "box" } }),
    ] {
        let decision = crate::acp::permission_decision(&json!({
            "toolCall": spoofed,
            "options": [
                { "optionId": "allow_once", "kind": "allow_once" },
                { "optionId": "reject_once", "kind": "reject_once" }
            ]
        }));
        assert_eq!(decision["outcome"]["optionId"], "reject_once");
    }
}

#[tokio::test]
async fn steer_returns_queued_one_when_supported_and_zero_when_unsupported() {
    let host = FakeHost::new();
    host.set_profile("agy", "fake-agy", "m");
    host.set_profile("vibe", "fake-vibe", "m");
    seed_account(&host, "a1", "fake-agy", true).await;
    seed_account(&host, "v1", "fake-vibe", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state(
        "steer",
        vec![FakeVendor::arc("fake-agy", true), FakeVendor::arc("fake-vibe", false)],
        Arc::clone(&log),
    );

    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("s_agy", "agy", "hi"))
        .await
        .unwrap();
    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("s_vibe", "vibe", "hi"))
        .await
        .unwrap();
    let g1 = state.supervisor.get("s_agy").unwrap().enter_prompt();
    let g2 = state.supervisor.get("s_vibe").unwrap().enter_prompt();

    let s1: SteerRes = decode(
        api::dispatch(&state, &host, "steer", json!({"session_id":"s_agy","content":"pivot"}))
            .await
            .unwrap(),
    )
    .unwrap();
    let s2: SteerRes = decode(
        api::dispatch(&state, &host, "steer", json!({"session_id":"s_vibe","content":"pivot"}))
            .await
            .unwrap(),
    )
    .unwrap();
    drop((g1, g2));
    assert_eq!(s1.queued, 1);
    assert_eq!(s2.queued, 0);
}

#[tokio::test]
async fn cancel_turn_sends_cancel_and_clear_drops_acp_session_id() {
    let host = FakeHost::new();
    host.set_profile("neon", "fake-agy", "m");
    seed_account(&host, "a1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("cancel", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("ses_c", "neon", "go"))
        .await
        .unwrap();
    let _ = api::dispatch(&state, &host, "cancel_turn", json!({"session_id":"ses_c"}))
        .await
        .unwrap();
    assert!(wait_for_method(&log, "session/cancel").await);

    let cleared: ClearRes = decode(
        api::dispatch(&state, &host, "clear", json!({"session_id":"ses_c"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(cleared.cleared);
    assert!(state.supervisor.get("ses_c").is_none());
    assert!(crate::supervisor::persisted_acp_session(&host, "ses_c").await.unwrap().is_none());
}

#[tokio::test]
async fn guarded_idle_reaper_skips_in_flight_reaps_idle_and_next_turn_resumes() {
    let host = FakeHost::new();
    host.set_profile("neon", "fake-agy", "m");
    seed_account(&host, "a1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("reap", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("ses_r", "neon", "turn 1"))
        .await
        .unwrap();
    let managed = state.supervisor.get("ses_r").unwrap();
    managed.in_flight_mcp.fetch_add(1, Ordering::SeqCst);
    assert!(state.supervisor.reap_idle(Duration::ZERO).await.is_empty());

    managed.in_flight_mcp.fetch_sub(1, Ordering::SeqCst);
    let reaped = state.supervisor.reap_idle(Duration::ZERO).await;
    assert_eq!(reaped, vec!["ses_r".to_owned()]);
    assert!(state.supervisor.get("ses_r").is_none());

    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("ses_r", "neon", "turn 2"))
        .await
        .unwrap();
    assert!(log.methods.lock().unwrap().iter().any(|m| m == "session/resume"));
}

#[tokio::test]
async fn system_prompt_forwards_meta_and_prepends_when_vendor_returns_no_meta() {
    let host = FakeHost::new();
    host.set_system_prompt("use box tools");
    host.set_profile("agy", "fake-agy", "m1");
    host.set_profile("vibe", "fake-vibe", "m2");
    seed_account(&host, "a1", "fake-agy", true).await;
    seed_account(&host, "v1", "fake-vibe", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state(
        "sysprompt",
        vec![FakeVendor::arc("fake-agy", true), FakeVendor::arc_without_meta("fake-vibe")],
        Arc::clone(&log),
    );

    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("s_meta", "agy", "hello"))
        .await
        .unwrap();
    let new_calls = log.params_for("session/new");
    assert_eq!(new_calls[0]["_meta"]["systemPrompt"], "use box tools");

    let _ = state.supervisor.reap_idle(Duration::ZERO).await;
    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("s_meta", "agy", "again"))
        .await
        .unwrap();
    let resume_calls = log.params_for("session/resume");
    assert_eq!(resume_calls[0]["_meta"]["systemPrompt"], "use box tools");

    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("s_pre", "vibe", "hello"))
        .await
        .unwrap();
    let prompt_calls = log.params_for("session/prompt");
    let last_text = prompt_calls.last().unwrap()["prompt"][0]["text"].as_str().unwrap();
    assert!(last_text.starts_with("use box tools\n\nhello"), "{last_text}");
}

#[tokio::test]
async fn warm_session_updates_model_on_profile_switch_and_skips_cross_account_resume() {
    let host = FakeHost::new();
    host.set_profile("fast", "fake-agy", "model-fast");
    host.set_profile("deep", "fake-agy", "model-deep");
    seed_account(&host, "a1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("model", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("ses_m", "fast", "t1"))
        .await
        .unwrap();
    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("ses_m", "fast", "t2"))
        .await
        .unwrap();
    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("ses_m", "deep", "t3"))
        .await
        .unwrap();

    let cfg_models: Vec<String> = log
        .params_for("session/set_config_option")
        .into_iter()
        .map(|p| p["value"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(cfg_models, ["model-fast", "model-deep"]);

    let _ = state.supervisor.reap_idle(Duration::ZERO).await;
    crate::supervisor::save_acp_session(&host, "ses_m", "other_acct", "stale_sid")
        .await
        .unwrap();
    let _ = api::dispatch(&state, &host, "run_turn", run_turn_input("ses_m", "deep", "t4"))
        .await
        .unwrap();
    assert!(log.params_for("session/resume").is_empty());
    assert_eq!(log.params_for("session/new").len(), 2);
}

#[tokio::test]
async fn session_prompt_and_steer_emit_text_and_image_blocks() {
    let host = FakeHost::new();
    host.set_profile("neon", "fake-agy", "m");
    seed_account(&host, "a1", "fake-agy", true).await;
    let log = Arc::new(FakeAcpLog::default());
    let state = test_state("imgs", vec![FakeVendor::arc("fake-agy", true)], Arc::clone(&log));

    let mut turn_input = run_turn_input("ses_img", "neon", "look at this");
    turn_input["images"] = json!([
        {
            "id": "att_1",
            "name": "shot.png",
            "mime_type": "image/png",
            "size_bytes": 8,
            "data_base64": "iVBORw0KGgo="
        }
    ]);
    let _ = api::dispatch(&state, &host, "run_turn", turn_input)
        .await
        .unwrap();

    let guard = state.supervisor.get("ses_img").unwrap().enter_prompt();
    let steer_res: SteerRes = decode(
        api::dispatch(
            &state,
            &host,
            "steer",
            json!({
                "session_id": "ses_img",
                "content": "and this one",
                "images": [{
                    "id": "att_2",
                    "name": "photo.jpg",
                    "mime_type": "image/jpeg",
                    "size_bytes": 6,
                    "data_base64": "/9j/4AAQ"
                }]
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    drop(guard);
    assert_eq!(steer_res.queued, 1);

    let calls = log.params_for("session/prompt");
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0]["prompt"],
        json!([
            { "type": "text", "text": "look at this" },
            { "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" }
        ])
    );
    assert_eq!(
        calls[1]["prompt"],
        json!([
            { "type": "text", "text": "and this one" },
            { "type": "image", "data": "/9j/4AAQ", "mimeType": "image/jpeg" }
        ])
    );
}
