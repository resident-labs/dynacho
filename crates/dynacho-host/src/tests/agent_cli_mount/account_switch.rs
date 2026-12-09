use std::sync::Arc;
use std::time::Duration;

use dyna_accounts_contracts::{
    ACCOUNT_SET_PREFERRED, ROUTING_SNAPSHOT, RoutingAccountView, RoutingSnapshotRes,
    SESSION_BINDING, SET_SOFT_PIN, SessionBindingRes,
};
use nacho_kernel::Kernel;
use tokio::sync::mpsc;

use super::recovery::{
    ROOMS, call, handoff_parts, next_settle, prompt_text, subscribe_settlements,
};
use super::restriction::SwitchEvents;
use super::*;

mod completion_warning;
mod prompt_diff;
mod refused;

const A: &str = "switch-account-a";
const B: &str = "switch-account-b";
const A_HANDLE: &str = "native-switch-account-a";
const B_HANDLE: &str = "native-switch-account-b";
const PROFILE: &str = "acp-switch-fixture";
const HISTORY: &str = "Remember the project marker Coral-12.";
const REFUSED: &str = "Please run the request marked Quota-73.";
const NEXT: &str = "Please handle a separate request marked Pebble-81.";
const A_ANSWER: &str = "Answered on switch-account-a.";
const B_ANSWER: &str = "Answered on switch-account-b.";
const HANDOFF: &str = "Provider context handoff.";

#[derive(Clone, Copy)]
struct Vendor {
    id: &'static str,
    model: &'static str,
    quota_code: i32,
    quota_message: &'static str,
}

const AGY: Vendor = Vendor {
    id: "antigravity",
    model: "gemini-3-pro",
    quota_code: 429,
    quota_message: "Fixture quota reached. Resets in 8h.",
};
const VIBE: Vendor = Vendor {
    id: "mistral-vibe",
    model: "devstral-2",
    quota_code: -31001,
    quota_message: "Fixture rate limit reached",
};

#[tokio::test]
async fn rooms_switches_acp_accounts_after_first_prompt_quota() {
    for vendor in [AGY, VIBE] {
        let mut room = SwitchRoom::boot(vendor, true).await;
        room.dm(REFUSED).await;
        assert_quota_continuation(&mut room).await;
        let frames = room.wire();
        let [a, b] = prompts(&frames)[..] else {
            panic!("expected one refused A prompt and one fresh B prompt: {frames:?}");
        };
        assert_eq!(a["account"], A);
        assert_eq!(a["params"]["sessionId"], A_HANDLE);
        assert_eq!(prompt_text(a).matches(REFUSED).count(), 1);
        assert_continuation_prompt(b, false);
        assert_fresh_b(&frames);
        assert_eq!(room.launches(), [A, B]);
        room.finish().await;
    }
}

#[tokio::test]
async fn rooms_switches_acp_accounts_after_quota_on_a_used_conversation() {
    for vendor in [AGY, VIBE] {
        let mut room = SwitchRoom::boot(vendor, true).await;
        room.dm(HISTORY).await;
        let prior = room.settled().await;
        assert_completed(&prior, A_ANSWER);

        room.dm(REFUSED).await;
        assert_quota_continuation(&mut room).await;
        let frames = room.wire();
        let [history, a, b] = prompts(&frames)[..] else {
            panic!("expected two prompts on A and one continuation on B: {frames:?}");
        };
        for frame in [history, a] {
            assert_eq!(frame["account"], A);
            assert_eq!(frame["params"]["sessionId"], A_HANDLE);
        }
        assert_eq!(prompt_text(history).matches(HISTORY).count(), 1);
        assert_eq!(prompt_text(a).matches(REFUSED).count(), 1);
        assert_continuation_prompt(b, true);
        assert_fresh_b(&frames);
        assert_eq!(room.launches(), [A, B]);
        room.finish().await;
    }
}

async fn assert_quota_continuation(room: &mut SwitchRoom) {
    let refused = room.settled().await;
    assert_failure(&refused, room.vendor.quota_message);
    assert_eq!(refused["continuation_committed"], true, "{refused}");
    let completed = room.settled().await;
    assert_completed(&completed, B_ANSWER);
    assert_ne!(completed["turn_id"], refused["turn_id"]);
    assert_eq!(room.switches.count(), 1);
    assert_eq!(room.account(A).await.state, "spent");
    assert!(room.account(B).await.rank.is_some());
    let owner = room.binding().await.owner.unwrap();
    assert_eq!(owner.account_id, B);
    assert_eq!(owner.native_session_id, B_HANDLE);
}

fn assert_continuation_prompt(frame: &Value, had_prior_success: bool) {
    let (history, current) = handoff_parts(frame);
    assert_eq!(history.matches(HANDOFF).count(), 1, "{history}");
    assert_eq!(history.matches(REFUSED).count(), 1, "{history}");
    assert_eq!(history.contains(HISTORY), had_prior_success, "{history}");
    assert_eq!(history.contains(A_ANSWER), had_prior_success, "{history}");
    assert_eq!(current, "Continue where you left off.");
}

fn assert_fresh_b(frames: &[Value]) {
    let b: Vec<_> = frames
        .iter()
        .filter(|frame| frame["account"] == B)
        .collect();
    let methods: Vec<_> = b
        .iter()
        .map(|frame| frame["method"].as_str().unwrap())
        .collect();
    assert_eq!(methods.first(), Some(&"initialize"), "{b:?}");
    assert_eq!(
        methods
            .iter()
            .filter(|&&method| method == "session/new")
            .count(),
        1,
        "{b:?}"
    );
    assert!(
        !methods
            .iter()
            .any(|method| matches!(*method, "session/resume" | "session/load")),
        "{b:?}"
    );
    assert_eq!(methods.last(), Some(&"session/prompt"), "{b:?}");
    assert_eq!(b.last().unwrap()["params"]["sessionId"], B_HANDLE);
    assert_eq!(
        frames
            .iter()
            .filter(|f| f["account"] == A && f["method"] == "session/new")
            .count(),
        1
    );
}

fn assert_failure(event: &Value, message: &str) {
    assert_eq!(event["outcome"], "failed", "{event}");
    assert!(
        event["error"].as_str().unwrap().contains(message),
        "{event}"
    );
}

fn assert_completed(event: &Value, answer: &str) {
    assert_eq!(event["outcome"], "completed", "{event}");
    assert_eq!(event["final_text"], answer, "{event}");
    assert_ne!(event["continuation_committed"], true, "{event}");
}

fn prompts(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .collect()
}

struct SwitchRoom {
    dir: tempfile::TempDir,
    host: DynachoHost,
    vendor: Vendor,
    room_id: String,
    sid: String,
    settlements: mpsc::UnboundedReceiver<Value>,
    switches: Arc<SwitchEvents>,
}

impl SwitchRoom {
    async fn boot(vendor: Vendor, has_alternate: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let host = boot_with_fake_cli(dir.path(), include_str!("account_switch/fake-acp.sh")).await;
        let settlements = subscribe_settlements(&host).await;
        let switches = Arc::new(SwitchEvents::default());
        host.kernel
            .register_plugin(switches.clone(), Payload::empty())
            .await
            .unwrap();
        upsert_account(&host, A, vendor.id).await;
        if has_alternate {
            upsert_account(&host, B, vendor.id).await;
        }
        let kernel = &host.kernel;
        accounts_write(
            kernel,
            ACCOUNT_SET_PREFERRED,
            json!({"account_id": A, "preferred": true}),
        )
        .await;
        call(
            kernel,
            dyna_profiles::SERVICE,
            "create",
            json!({
                "profile": {"name": PROFILE, "provider": vendor.id, "model": vendor.model, "codemode_only": false}
            }),
        )
        .await;
        let room = call(
            kernel,
            ROOMS,
            "create_room",
            json!({
                "name": "ACP account switch fixture", "root_profile": PROFILE, "root_host": "local"
            }),
        )
        .await;
        let fixture = Self {
            dir,
            host,
            vendor,
            settlements,
            switches,
            room_id: room["room"]["id"].as_str().unwrap().to_owned(),
            sid: room["root_session"]["id"].as_str().unwrap().to_owned(),
        };
        fixture.refuse_on_a(vendor.quota_code, vendor.quota_message);
        fixture
    }

    fn refuse_on_a(&self, code: i32, message: &str) {
        fs::write(
            self.dir.path().join("acp-refusal.json"),
            format!("{}\n", json!({"code": code, "message": message})),
        )
        .unwrap();
    }

    async fn dm(&self, text: &str) {
        call(
            &self.host.kernel,
            ROOMS,
            "owner_dm",
            json!({
                "room_id": self.room_id, "session_id": self.sid, "text": text
            }),
        )
        .await;
    }

    async fn settled(&mut self) -> Value {
        let result = next_settle(&mut self.settlements).await;
        assert_eq!(result["session_id"], self.sid, "{result}");
        result
    }

    async fn quiet(&mut self) {
        let unexpected =
            tokio::time::timeout(Duration::from_millis(250), self.settlements.recv()).await;
        assert!(unexpected.is_err(), "unexpected settlement: {unexpected:?}");
    }

    async fn pin(&self, account: &str) {
        accounts_write(
            &self.host.kernel,
            SET_SOFT_PIN,
            json!({
                "session_id": self.sid, "provider_id": self.vendor.id, "account_id": account
            }),
        )
        .await;
    }

    async fn account(&self, id: &str) -> RoutingAccountView {
        let snapshot: RoutingSnapshotRes = serde_json::from_value(
            call(
                &self.host.kernel,
                ACCOUNTS_SERVICE,
                ROUTING_SNAPSHOT,
                json!({
                    "provider_id": self.vendor.id, "model": self.vendor.model
                }),
            )
            .await,
        )
        .unwrap();
        snapshot
            .accounts
            .into_iter()
            .find(|account| account.account_id == id)
            .unwrap()
    }

    async fn binding(&self) -> SessionBindingRes {
        serde_json::from_value(
            call(
                &self.host.kernel,
                dyna_acp_providers::SERVICE,
                SESSION_BINDING,
                json!({"session_id": self.sid}),
            )
            .await,
        )
        .unwrap()
    }

    fn launches(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join("acp-launches"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn wire(&self) -> Vec<Value> {
        wire_requests(self.dir.path())
    }

    async fn finish(mut self) {
        self.quiet().await;
        self.host.shutdown().await;
    }
}

async fn accounts_write(kernel: &Kernel, method: &str, body: Value) {
    kernel
        .call_service(ACCOUNTS_SERVICE, method, Payload::json(&body).unwrap())
        .await
        .unwrap_or_else(|error| panic!("{method}: {error}"));
}
