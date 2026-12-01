#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::{Arc, Mutex};

use nacho_contracts::ui::UiActionReq;
use serde_json::{Value, json};
use tempfile::TempDir;

use common::{FakeHost, FakeRelay, FakeTunnelRunner, TEST_ORIGIN, TestBrowserKey};
use dyna_connect_plugin::crypto::device_verification_code;
use dyna_connect_plugin::files::ConnectFiles;
use dyna_connect_plugin::operations::{LinkOperations, PollOutcome, poll_once};
use dyna_connect_plugin::sessions::SessionManager;
use dyna_connect_plugin::settings::{
    self, ACTION_APPROVE, ACTION_CANCEL, ACTION_DENY, ACTION_KEEP, ACTION_REQUIRE_APPROVAL,
    ACTION_REVOKE_DEVICE, ACTION_REVOKE_DEVICE_ASK, ACTION_REVOKE_SESSION,
    ACTION_REVOKE_SESSION_ASK, ACTION_START, ACTION_UNLINK, ACTION_UNLINK_ASK, Parts, Ui,
};
use dyna_connect_plugin::{
    ConnectSession, Host, LinkAttemptState, PendingApproval, ReportedEndpoint, TunnelContext,
    TunnelSupervisor, store,
};

struct Pane {
    _tmp: TempDir,
    relay: FakeRelay,
    host: Arc<FakeHost>,
    files: Arc<ConnectFiles>,
    parts: Parts,
    ui: Ui,
}

impl Pane {
    async fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let relay = FakeRelay::start().await;
        let host = Arc::new(FakeHost::new(1_700_000_000));
        let files = Arc::new(ConnectFiles::open(tmp.path()).unwrap());
        let routes = Arc::new(Mutex::new(vec![ReportedEndpoint {
            kind: "loopback".to_owned(),
            http_base_url: "http://127.0.0.1:7430".to_owned(),
            network: None,
        }]));
        let dyn_host: Arc<dyn Host> = Arc::clone(&host) as Arc<dyn Host>;
        let tunnel = Arc::new(TunnelSupervisor::start(TunnelContext {
            files: Arc::clone(&files),
            host: Arc::clone(&dyn_host),
            runner: Arc::new(FakeTunnelRunner::new(true)),
            app_port: 7430,
            enabled: true,
            routes: Arc::clone(&routes),
            backoff_base_ms: 20,
        }));
        let ops = Arc::new(LinkOperations::new(
            Arc::clone(&files),
            7430,
            Some(60_000),
            tunnel,
            Arc::clone(&routes),
        ));
        let sessions = Arc::new(SessionManager::new(Arc::clone(&files), None, routes));
        let parts = Parts {
            host: dyn_host,
            ops,
            sessions,
            relay: Some(relay.base_url.clone()),
        };
        Self {
            _tmp: tmp,
            relay,
            host,
            files,
            parts,
            ui: Ui::default(),
        }
    }

    async fn act(&self, action_id: &str, payload: Value) -> bool {
        let req = UiActionReq {
            surface_id: "test".to_owned(),
            plugin_id: dyna_connect_plugin::ID.to_owned(),
            service: dyna_connect_plugin::SERVICE.to_owned(),
            action_id: action_id.to_owned(),
            payload,
        };
        settings::handle_action(&self.parts, &self.ui, req).await.ok
    }

    async fn render(&self) -> Value {
        let surface = settings::render(&self.parts, &self.ui).await;
        assert_eq!(surface.plugin_id, dyna_connect_plugin::ID);
        assert_eq!(surface.service, dyna_connect_plugin::SERVICE);
        serde_json::to_value(surface.root).unwrap()
    }

    async fn link(&self) {
        assert!(self.act(ACTION_START, json!({})).await);
        self.parts.ops.stop();
        self.relay.approve_link();
        let outcome = poll_once(self.host.as_ref(), &self.files, &[], 7430)
            .await
            .unwrap();
        assert_eq!(outcome, PollOutcome::Linked);
    }

    async fn attempt_state(&self) -> LinkAttemptState {
        self.parts
            .ops
            .status(self.host.as_ref())
            .await
            .unwrap()
            .attempt_state
    }
}

fn find<'a>(node: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
    match node {
        Value::Object(map) => {
            if map.get(key).and_then(Value::as_str) == Some(value) {
                return Some(node);
            }
            map.values().find_map(|child| find(child, key, value))
        }
        Value::Array(items) => items.iter().find_map(|child| find(child, key, value)),
        _ => None,
    }
}

fn texts(node: &Value) -> String {
    let mut out = Vec::new();
    collect(node, &mut out);
    out.join("\n")
}

fn collect(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            for field in ["value", "label"] {
                if let Some(text) = map.get(field).and_then(Value::as_str) {
                    out.push(text.to_owned());
                }
            }
            map.values().for_each(|child| collect(child, out));
        }
        Value::Array(items) => items.iter().for_each(|child| collect(child, out)),
        _ => {}
    }
}

fn pending(jkt: &str, expires_at: i64) -> PendingApproval {
    PendingApproval {
        jkt: jkt.to_owned(),
        verification_code: device_verification_code(jkt),
        code_hash: "hash".to_owned(),
        origin: TEST_ORIGIN.to_owned(),
        relay_device: "dev_phone_1".to_owned(),
        user: "usr_1".to_owned(),
        epoch: 1,
        generation: 1,
        expires_at,
    }
}

fn session(id: &str, jkt: &str, now: i64, end: i64) -> ConnectSession {
    ConnectSession {
        id: id.to_owned(),
        device: "cd_1".to_owned(),
        relay_device: "dev_phone_1".to_owned(),
        origin: TEST_ORIGIN.to_owned(),
        jkt: jkt.to_owned(),
        user: "usr_1".to_owned(),
        epoch: 1,
        generation: 1,
        token_hash: "token".to_owned(),
        prev_token_hash: None,
        prev_valid_until: None,
        created: now,
        grant_checked_at: now,
        access_until: now + 900,
        end,
    }
}

#[tokio::test]
async fn an_unlinked_machine_offers_to_turn_on_connect_and_lists_its_ways_in() {
    let pane = Pane::new().await;
    let root = pane.render().await;
    let start = find(&root, "id", "connect-start").expect("a Turn on Connect button");
    assert_eq!(start["action_id"], ACTION_START);
    assert_eq!(start["service"], dyna_connect_plugin::SERVICE);
    let all = texts(&root);
    assert!(all.contains("Sharing & access"), "{all}");
    assert!(all.contains("Local address"), "{all}");
    assert!(all.contains("http://127.0.0.1:7430"), "{all}");
    assert!(all.contains("Off"), "{all}");
    assert!(all.contains("No trusted devices yet"), "{all}");
    let toggle = find(&root, "id", "connect-require-approval").unwrap();
    assert_eq!(toggle["checked"], false);
}

#[tokio::test]
async fn turning_on_connect_shows_the_link_code_and_cancel_puts_it_back() {
    let pane = Pane::new().await;
    assert!(pane.act(ACTION_START, json!({})).await);
    pane.parts.ops.stop();
    assert_eq!(pane.attempt_state().await, LinkAttemptState::Pending);
    let root = pane.render().await;
    let status = pane.parts.ops.status(pane.host.as_ref()).await.unwrap();
    let all = texts(&root);
    assert!(all.contains("Waiting for your approval"), "{all}");
    assert!(all.contains(status.user_code.as_deref().unwrap()), "{all}");
    assert!(
        all.contains(status.fingerprint.as_deref().unwrap()),
        "{all}"
    );
    assert!(find(&root, "id", "connect-copy-url").is_some());
    assert!(find(&root, "id", "connect-start").is_none());

    assert!(pane.act(ACTION_CANCEL, json!({})).await);
    assert_eq!(pane.attempt_state().await, LinkAttemptState::Canceled);
    assert!(find(&pane.render().await, "id", "connect-start").is_some());
}

#[tokio::test]
async fn a_linked_machine_shows_its_facts_and_unlinks_only_after_confirming() {
    let pane = Pane::new().await;
    pane.link().await;
    let root = pane.render().await;
    let status = pane.parts.ops.status(pane.host.as_ref()).await.unwrap();
    let all = texts(&root);
    assert!(all.contains("On"), "{all}");
    assert!(all.contains(status.app.as_deref().unwrap()), "{all}");
    assert!(
        all.contains(status.fingerprint.as_deref().unwrap()),
        "{all}"
    );
    assert!(find(&root, "id", "connect-unlink").is_none());

    assert!(!pane.act(ACTION_UNLINK, json!({})).await);
    assert!(store::get_link(pane.host.as_ref()).await.unwrap().is_some());

    assert!(pane.act(ACTION_UNLINK_ASK, json!({})).await);
    assert!(find(&pane.render().await, "id", "connect-unlink").is_some());
    assert!(pane.act(ACTION_KEEP, json!({})).await);
    assert!(find(&pane.render().await, "id", "connect-unlink").is_none());

    assert!(pane.act(ACTION_UNLINK_ASK, json!({})).await);
    assert!(pane.act(ACTION_UNLINK, json!({})).await);
    assert!(store::get_link(pane.host.as_ref()).await.unwrap().is_none());
    assert!(pane.relay.state.lock().unwrap().unlinked);
    let root = pane.render().await;
    assert!(find(&root, "id", "connect-start").is_some());
    assert!(texts(&root).contains("Connect is off"));
}

#[tokio::test]
async fn the_approval_toggle_sets_and_clears_the_setting() {
    let pane = Pane::new().await;
    assert!(
        pane.act(ACTION_REQUIRE_APPROVAL, json!({ "checked": true }))
            .await
    );
    let settings = store::get_settings(pane.host.as_ref()).await.unwrap();
    assert!(settings.require_device_approval);
    let root = pane.render().await;
    let toggle = find(&root, "id", "connect-require-approval").unwrap();
    assert_eq!(toggle["checked"], true);
    assert_eq!(toggle["payload"]["checked"], false);

    assert!(pane.act(ACTION_REQUIRE_APPROVAL, json!({})).await);
    let settings = store::get_settings(pane.host.as_ref()).await.unwrap();
    assert!(!settings.require_device_approval);
}

#[tokio::test]
async fn approving_a_waiting_device_trusts_it_and_denying_drops_the_request() {
    let pane = Pane::new().await;
    let now = pane.host.now();
    let phone = TestBrowserKey::from_seed([7; 32]);
    let laptop = TestBrowserKey::from_seed([9; 32]);
    for key in [&phone, &laptop] {
        store::put_pending_approval(pane.host.as_ref(), &pending(&key.jkt, now + 600))
            .await
            .unwrap();
    }
    let root = pane.render().await;
    let all = texts(&root);
    assert!(all.contains("DEVICE APPROVAL · 2 WAITING"), "{all}");
    let code = device_verification_code(&phone.jkt);
    let approve = find(&root, "id", &format!("connect-approve-{code}")).unwrap();
    assert_eq!(approve["payload"]["jkt"], phone.jkt.as_str());

    assert!(pane.act(ACTION_APPROVE, json!({ "jkt": &phone.jkt })).await);
    assert!(pane.act(ACTION_DENY, json!({ "jkt": &laptop.jkt })).await);
    let host = pane.host.as_ref();
    assert!(store::get_device(host, &phone.jkt).await.unwrap().is_some());
    assert!(
        store::get_device(host, &laptop.jkt)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store::list_pending_approvals(host, now)
            .await
            .unwrap()
            .is_empty()
    );
    let all = texts(&pane.render().await);
    assert!(all.contains("TRUSTED DEVICES · 1"), "{all}");
    assert!(!all.contains("WAITING"), "{all}");
}

#[tokio::test]
async fn revoking_a_device_or_a_sign_in_asks_first() {
    let pane = Pane::new().await;
    let now = pane.host.now();
    let phone = TestBrowserKey::from_seed([7; 32]);
    let host = pane.host.as_ref();
    store::put_pending_approval(host, &pending(&phone.jkt, now + 600))
        .await
        .unwrap();
    assert!(pane.act(ACTION_APPROVE, json!({ "jkt": &phone.jkt })).await);
    store::put_session(host, &session("cs_soon", &phone.jkt, now, now + 2 * 86_400))
        .await
        .unwrap();
    store::put_session(
        host,
        &session("cs_later", &phone.jkt, now, now + 20 * 86_400),
    )
    .await
    .unwrap();
    let all = texts(&pane.render().await);
    assert!(all.contains("SIGNED IN · 2"), "{all}");
    assert!(all.contains("Ends in 2 days"), "{all}");
    assert!(!all.contains("Ends in 20 days"), "{all}");

    let later = json!({ "session_id": "cs_later" });
    assert!(!pane.act(ACTION_REVOKE_SESSION, later.clone()).await);
    assert!(
        store::get_session(host, "cs_later")
            .await
            .unwrap()
            .is_some()
    );
    assert!(pane.act(ACTION_REVOKE_SESSION_ASK, later.clone()).await);
    assert!(
        find(
            &pane.render().await,
            "id",
            "connect-revoke-session-cs_later"
        )
        .is_some()
    );
    assert!(pane.act(ACTION_REVOKE_SESSION, later).await);
    assert!(
        store::get_session(host, "cs_later")
            .await
            .unwrap()
            .is_none()
    );

    let device = json!({ "jkt": &phone.jkt });
    assert!(pane.act(ACTION_REVOKE_DEVICE_ASK, device.clone()).await);
    assert!(pane.act(ACTION_REVOKE_DEVICE, device).await);
    assert!(store::get_device(host, &phone.jkt).await.unwrap().is_none());
    assert!(store::get_session(host, "cs_soon").await.unwrap().is_none());
    let all = texts(&pane.render().await);
    assert!(all.contains("No trusted devices yet"), "{all}");
    assert!(all.contains("Nobody is signed in through Connect"), "{all}");
}
