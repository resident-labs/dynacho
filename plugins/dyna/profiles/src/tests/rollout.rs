use std::sync::atomic::{AtomicBool, Ordering};

use dyna_accounts_contracts::{AccountProvider, AuthKind, ProviderCapability};
use dyna_session_contracts::{METHOD_STAGE_API_TURN, METHOD_VERIFY_STAGED_TURN};
use nacho_contracts::ui::UiActionReq;
use serde_json::{Value, json};

use super::settings::{find, render, texts};
use super::{FakeHost, TEST_POOL_SERVICE, call, profile};
use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{ID, NAMESPACE, SERVICE};
use crate::settings::{
    self, ACTION_CODEMODE_ONLY, ACTION_NEW, ACTION_OPEN, ACTION_PROVIDER, ACTION_SAVE, Ui,
    field_id,
};

fn provider(
    id: &str,
    runtime_id: Option<&str>,
    capabilities: Vec<ProviderCapability>,
) -> AccountProvider {
    AccountProvider {
        id: id.to_owned(),
        name: id.to_owned(),
        icon: "sparkles".to_owned(),
        service: if runtime_id.is_some() {
            "mock.agent_cli".to_owned()
        } else {
            TEST_POOL_SERVICE.to_owned()
        },
        runtime_id: runtime_id.map(str::to_owned),
        auth_kind: AuthKind::SignIn,
        capabilities,
    }
}

fn seed_legacy_kv(host: &FakeHost, name: &str, provider_id: &str, codemode_only: bool) {
    let mut value = profile(name, provider_id, "mock-model");
    if codemode_only {
        value["codemode_only"] = json!(true);
    }
    host.kv
        .lock()
        .unwrap()
        .insert((NAMESPACE.to_owned(), format!("profile:{name}")), value);
}

fn mixed_providers() -> Vec<AccountProvider> {
    vec![
        provider("anthropic", None, vec![ProviderCapability::Usage]),
        provider("openai", None, vec![ProviderCapability::Usage]),
        provider(
            "antigravity",
            Some("agent-cli"),
            vec![ProviderCapability::Preferred, ProviderCapability::CliCodemodeOnly],
        ),
        provider(
            "claude-code",
            Some("agent-cli"),
            vec![ProviderCapability::Preferred, ProviderCapability::CliCodemodeOnly],
        ),
        provider("claude", Some("agent-cli"), vec![ProviderCapability::Preferred]),
    ]
}

#[test]
fn rollout_switches_supported_reports_statuses_and_second_run_is_noop() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "native-old", "anthropic", false);
    seed_legacy_kv(&host, "acp-capable", "antigravity", false);
    seed_legacy_kv(&host, "acp-unsupported", "claude", false);
    seed_legacy_kv(&host, "missing-provider", "unregistered", false);
    seed_legacy_kv(&host, "already-on", "openai", true);
    host.kv.lock().unwrap().insert(
        (NAMESPACE.to_owned(), "profile:broken".to_owned()),
        json!({ "not_a_profile": 123 }),
    );

    let before = call(&host, "get", json!({ "name": "native-old" })).unwrap();
    assert!(!before["profile"]["codemode_only"].as_bool().unwrap_or(false));

    let first = call(&host, "rollout_codemode_only", json!({})).unwrap();
    fn statuses(report: &Value) -> Vec<(&str, &str)> {
        report["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["name"].as_str().unwrap(), p["status"].as_str().unwrap()))
            .collect()
    }
    assert_eq!(
        statuses(&first),
        vec![
            ("acp-capable", "switched"),
            ("acp-unsupported", "unsupported"),
            ("already-on", "already_on"),
            ("broken", "malformed"),
            ("missing-provider", "unsupported"),
            ("native-old", "switched"),
        ]
    );
    assert!(
        first["profiles"][3]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("profile:broken"))
    );

    let writes_before = host
        .calls_to(nacho_contracts::services::STORAGE, "kv_put")
        .len();
    let second = call(&host, "rollout_codemode_only", json!({})).unwrap();
    let writes_after = host
        .calls_to(nacho_contracts::services::STORAGE, "kv_put")
        .len();
    assert_eq!(writes_before, writes_after);
    assert_eq!(
        statuses(&second),
        vec![
            ("acp-capable", "already_on"),
            ("acp-unsupported", "unsupported"),
            ("already-on", "already_on"),
            ("broken", "malformed"),
            ("missing-provider", "unsupported"),
            ("native-old", "already_on"),
        ]
    );
}

#[test]
fn new_profiles_default_to_codemode_only_on_supported_and_false_on_unsupported() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    host.add_session("ses_root", "room_1", "");

    let native = call(
        &host,
        "create",
        json!({ "profile": profile("new-native", "anthropic", "claude-opus-4-5") }),
    )
    .unwrap();
    assert_eq!(native["profile"]["codemode_only"], true);

    let acp = call(
        &host,
        "create",
        json!({ "profile": profile("new-agy", "antigravity", "gemini-3-pro") }),
    )
    .unwrap();
    assert_eq!(acp["profile"]["codemode_only"], true);

    let unsupported = call(
        &host,
        "create",
        json!({ "profile": profile("new-claude", "claude", "claude-3") }),
    )
    .unwrap();
    assert!(!unsupported["profile"]["codemode_only"].as_bool().unwrap_or(false));

    let mut explicit_off = profile("opt-off", "anthropic", "claude-opus-4-5");
    explicit_off["codemode_only"] = json!(false);
    let tool_res = call(
        &host,
        "invoke_tool",
        json!({
            "session_id": "ses_root",
            "tool_name": "profile",
            "arguments": { "action": "create", "profile": explicit_off }
        }),
    )
    .unwrap();
    assert_eq!(tool_res["ok"], true, "{tool_res}");
    let got_off = call(&host, "get", json!({ "name": "opt-off" })).unwrap();
    assert!(!got_off["profile"]["codemode_only"].as_bool().unwrap_or(false));

    let tool_default = call(
        &host,
        "invoke_tool",
        json!({
            "session_id": "ses_root",
            "tool_name": "profile",
            "arguments": { "action": "create", "profile": profile("tool-native", "openai", "gpt-5") }
        }),
    )
    .unwrap();
    assert_eq!(tool_default["ok"], true, "{tool_default}");
    let got_default = call(&host, "get", json!({ "name": "tool-native" })).unwrap();
    assert_eq!(got_default["profile"]["codemode_only"], true);

    let mut explicit_bad = profile("bad-claude", "claude", "claude-3");
    explicit_bad["codemode_only"] = json!(true);
    call(&host, "create", json!({ "profile": explicit_bad })).unwrap();
    let err = call(&host, "resolve", json!({ "name": "bad-claude" })).unwrap_err();
    assert_eq!(err.code, "codemode_unsupported_provider");
}

fn complete_and_tool_names(host: &FakeHost, config: &Value, index: usize) -> Vec<String> {
    call(
        host,
        "complete",
        json!({
            "config": config,
            "messages": [{ "role": "user", "content": "step" }],
            "tools": [
                { "name": "read_file", "description": "read", "parameters": {} },
                { "name": "code_exec", "description": "code", "parameters": {} }
            ],
            "stream_session_id": "ses_parked",
        }),
    )
    .unwrap();
    host.calls_to(TEST_POOL_SERVICE, "complete")[index]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn rollout_preserves_parked_ordinary_turn_and_narrows_next_admitted_turn() {
    let mut host = FakeHost::new();
    host.codemode_tool = Some("code_exec");
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "parked-native", "anthropic", false);

    let parked_stage: Value = call(
        &host,
        METHOD_STAGE_API_TURN,
        json!({
            "session_id": "ses_parked",
            "turn_id": "turn_1",
            "account_id": "acc_1",
            "binding": {
                "provider_id": "anthropic",
                "model": "mock-model",
                "codemode_only": false
            }
        }),
    )
    .unwrap();
    let parked_config = parked_stage["model_config"].clone();

    let report = call(&host, "rollout_codemode_only", json!({})).unwrap();
    assert_eq!(report["profiles"][0]["status"], "switched");

    call(
        &host,
        METHOD_VERIFY_STAGED_TURN,
        json!({ "session_id": "ses_parked", "model_config": parked_config }),
    )
    .unwrap();
    assert_eq!(
        complete_and_tool_names(&host, &parked_config, 0),
        vec!["read_file", "code_exec"]
    );

    let resolved = call(&host, "resolve", json!({ "name": "parked-native" })).unwrap();
    assert_eq!(resolved["model_config"]["provider"], SERVICE);
    assert_eq!(resolved["api_binding"]["codemode_only"], true);

    let next_stage: Value = call(
        &host,
        METHOD_STAGE_API_TURN,
        json!({
            "session_id": "ses_parked",
            "turn_id": "turn_2",
            "account_id": "acc_1",
            "binding": resolved["api_binding"],
        }),
    )
    .unwrap();
    assert_eq!(
        complete_and_tool_names(&host, &next_stage["model_config"], 1),
        vec!["code_exec"]
    );
}

fn act(host: &FakeHost, ui: &Ui, action_id: &str, payload: Value) -> bool {
    let req = UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    };
    block_on(settings::handle_action(host, ui, req)).ok
}

struct InterleavingHost<'a> {
    inner: &'a FakeHost,
    fired: AtomicBool,
    on_profile_list: Box<dyn Fn(&FakeHost) + Send + Sync>,
}

impl Host for InterleavingHost<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let trigger = service == nacho_contracts::services::STORAGE
            && method == "kv_list"
            && input["prefix"].as_str() == Some("profile:");
        Box::pin(async move {
            let res = self.inner.call(service, method, input).await?;
            if trigger && !self.fired.swap(true, Ordering::SeqCst) {
                (self.on_profile_list)(self.inner);
            }
            Ok(res)
        })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.inner.emit_intercept(topic, data)
    }
}

#[test]
fn rollout_racing_settings_save_and_delete_preserves_edits_and_never_resurrects() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "race-edit", "anthropic", false);
    seed_legacy_kv(&host, "race-del", "anthropic", false);

    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "race-edit" })));
    let g = ui.get().editor.unwrap().generation;

    let racer = InterleavingHost {
        inner: &host,
        fired: AtomicBool::new(false),
        on_profile_list: Box::new(move |h| {
            let fields = json!({ field_id("description", g): "concurrent settings edit" });
            assert!(act(
                h,
                &ui,
                ACTION_SAVE,
                json!({ "generation": g, "fields": fields })
            ));
            super::edit(h, json!({ "action": "remove", "name": "race-del" })).unwrap();
        }),
    };
    let report = block_on(crate::api::dispatch(
        &racer,
        "rollout_codemode_only",
        json!({}),
    ))
    .unwrap();
    assert_eq!(
        report["profiles"],
        json!([{ "name": "race-edit", "provider": "anthropic", "status": "switched" }])
    );

    let edited = call(&host, "get", json!({ "name": "race-edit" })).unwrap();
    assert_eq!(edited["profile"]["description"], "concurrent settings edit");
    assert_eq!(edited["profile"]["codemode_only"], true);

    let deleted = call(&host, "get", json!({ "name": "race-del" })).unwrap_err();
    assert_eq!(deleted.code, "profile_not_found");
    assert!(
        !host
            .kv
            .lock()
            .unwrap()
            .contains_key(&(NAMESPACE.to_owned(), "profile_codemode:race-del".to_owned()))
    );
}

#[test]
fn settings_description_only_save_after_rollout_keeps_codemode_only_true() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "stale-form", "anthropic", false);

    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "stale-form" })));
    let g = ui.get().editor.unwrap().generation;
    assert!(!ui.get().editor.unwrap().codemode_only);

    let report = call(&host, "rollout_codemode_only", json!({})).unwrap();
    assert_eq!(report["profiles"][0]["status"], "switched");

    let fields = json!({ field_id("description", g): "edited after rollout" });
    assert!(act(
        &host,
        &ui,
        ACTION_SAVE,
        json!({ "generation": g, "fields": fields })
    ));
    let got = call(&host, "get", json!({ "name": "stale-form" })).unwrap();
    assert_eq!(got["profile"]["description"], "edited after rollout");
    assert_eq!(got["profile"]["codemode_only"], true);
}

#[test]
fn settings_provider_change_preserves_narrow_and_warns_while_resolve_fails_closed() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    call(
        &host,
        "create",
        json!({ "profile": profile("narrow-p", "anthropic", "claude-opus-4-5") }),
    )
    .unwrap();

    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "narrow-p" })));
    let g = ui.get().editor.unwrap().generation;
    assert!(ui.get().editor.unwrap().codemode_only);

    assert!(act(
        &host,
        &ui,
        ACTION_PROVIDER,
        json!({ "generation": g, "provider": "claude" })
    ));
    assert!(ui.get().editor.unwrap().codemode_only);
    let root = render(&host, &ui);
    let toggle = find(&root, "action_id", ACTION_CODEMODE_ONLY).unwrap();
    assert_eq!(toggle["checked"], true);
    assert!(
        texts(&root)
            .iter()
            .any(|t| t.contains("codemode_unsupported_provider"))
    );

    assert!(act(
        &host,
        &ui,
        settings::ACTION_MODEL,
        json!({ "generation": g, "model": "claude-3" })
    ));
    let fields = json!({ field_id("description", g): "moved to claude" });
    assert!(act(
        &host,
        &ui,
        ACTION_SAVE,
        json!({ "generation": g, "fields": fields })
    ));
    let err = call(&host, "resolve", json!({ "name": "narrow-p" })).unwrap_err();
    assert_eq!(err.code, "codemode_unsupported_provider");

    let ui_new = Ui::default();
    assert!(act(&host, &ui_new, ACTION_NEW, json!({})));
    let g_new = ui_new.get().editor.unwrap().generation;
    assert!(ui_new.get().editor.unwrap().codemode_only);
    *host.account_providers.lock().unwrap() = None;
    assert!(act(
        &host,
        &ui_new,
        ACTION_PROVIDER,
        json!({ "generation": g_new, "provider": "openai" })
    ));
    assert!(ui_new.get().editor.unwrap().codemode_only);
}

#[test]
fn settings_save_resets_touched_so_later_description_save_preserves_rollout() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    call(
        &host,
        "create",
        json!({ "profile": profile("toggle-save", "anthropic", "claude-opus-4-5") }),
    )
    .unwrap();

    let ui = Ui::default();
    assert!(act(&host, &ui, ACTION_OPEN, json!({ "name": "toggle-save" })));
    let g = ui.get().editor.unwrap().generation;
    assert!(act(
        &host,
        &ui,
        ACTION_CODEMODE_ONLY,
        json!({ "generation": g, "checked": false })
    ));
    assert!(act(
        &host,
        &ui,
        ACTION_SAVE,
        json!({ "generation": g, "fields": { field_id("description", g): "turned off" } })
    ));
    assert!(!ui.get().editor.unwrap().codemode_only_touched);

    let report = call(&host, "rollout_codemode_only", json!({})).unwrap();
    assert_eq!(report["profiles"][0]["status"], "switched");

    assert!(act(
        &host,
        &ui,
        ACTION_SAVE,
        json!({ "generation": g, "fields": { field_id("description", g): "second save" } })
    ));
    let got = call(&host, "get", json!({ "name": "toggle-save" })).unwrap();
    assert_eq!(got["profile"]["description"], "second save");
    assert_eq!(got["profile"]["codemode_only"], true);
}

#[test]
fn rollout_rereads_fresh_provider_when_switched_to_unsupported_mid_run() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "moving", "anthropic", false);

    let racer = InterleavingHost {
        inner: &host,
        fired: AtomicBool::new(false),
        on_profile_list: Box::new(|h| {
            let mut moved = profile("moving", "claude", "claude-3");
            moved["codemode_only"] = json!(false);
            h.kv
                .lock()
                .unwrap()
                .insert((NAMESPACE.to_owned(), "profile:moving".to_owned()), moved);
        }),
    };
    let report = block_on(crate::api::dispatch(
        &racer,
        "rollout_codemode_only",
        json!({}),
    ))
    .unwrap();
    assert_eq!(
        report["profiles"],
        json!([{
            "name": "moving",
            "provider": "claude",
            "status": "unsupported",
            "reason": "Provider 'claude' does not support codemode-only mode."
        }])
    );
    assert!(
        !host
            .kv
            .lock()
            .unwrap()
            .contains_key(&(NAMESPACE.to_owned(), "profile_codemode:moving".to_owned()))
    );
}

#[test]
fn rollout_reports_malformed_flag_and_key_name_mismatch_without_writing() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "bad-flag", "anthropic", false);
    host.kv.lock().unwrap().insert(
        (NAMESPACE.to_owned(), "profile_codemode:bad-flag".to_owned()),
        json!("not-a-bool"),
    );
    host.kv.lock().unwrap().insert(
        (NAMESPACE.to_owned(), "profile:alias-a".to_owned()),
        profile("alias-b", "anthropic", "claude-opus-4-5"),
    );

    let writes_before = host
        .calls_to(nacho_contracts::services::STORAGE, "kv_put")
        .len();
    let report = call(&host, "rollout_codemode_only", json!({})).unwrap();
    let writes_after = host
        .calls_to(nacho_contracts::services::STORAGE, "kv_put")
        .len();
    assert_eq!(writes_before, writes_after);

    let profiles = report["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 2, "{report}");
    assert_eq!(profiles[0]["name"], "alias-a");
    assert_eq!(profiles[0]["status"], "malformed");
    assert!(
        profiles[0]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("mismatched name"))
    );
    assert_eq!(profiles[1]["name"], "bad-flag");
    assert_eq!(profiles[1]["status"], "malformed");
    assert!(
        profiles[1]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("profile_codemode:bad-flag"))
    );
}

#[test]
fn claude_code_defaults_on_and_rolls_out_while_unsupported_cli_stays_off() {
    let host = FakeHost::new();
    host.set_account_providers(mixed_providers());
    seed_legacy_kv(&host, "legacy-claude-code", "claude-code", false);
    seed_legacy_kv(&host, "legacy-unsupported-cli", "claude", false);

    let report = call(&host, "rollout_codemode_only", json!({})).unwrap();
    assert_eq!(
        report["profiles"],
        json!([
            {
                "name": "legacy-claude-code",
                "provider": "claude-code",
                "status": "switched"
            },
            {
                "name": "legacy-unsupported-cli",
                "provider": "claude",
                "status": "unsupported",
                "reason": "Provider 'claude' does not support codemode-only mode."
            }
        ])
    );

    let created_claude = call(
        &host,
        "create",
        json!({ "profile": profile("new-claude-code", "claude-code", "claude-sonnet-4-6") }),
    )
    .unwrap();
    assert_eq!(created_claude["profile"]["codemode_only"], json!(true));

    let created_unsupported = call(
        &host,
        "create",
        json!({ "profile": profile("new-unsupported-cli", "claude", "legacy-1") }),
    )
    .unwrap();
    assert!(
        !created_unsupported["profile"]["codemode_only"]
            .as_bool()
            .unwrap_or(false)
    );
}
