use super::*;
use crate::manifest::NAMESPACE;
use nacho_contracts::agent::ClearRes;

const SESSION: &str = "ses-readiness-clear";

#[derive(Default)]
struct ClearHost {
    inner: FakeHost,
    delete_state: Mutex<Vec<(Option<Value>, Option<Value>)>>,
    snapshot_on_stop: Mutex<Option<String>>,
}

impl ClearHost {
    fn instance(&self) -> Option<Value> {
        self.get(&api::instance_key(SESSION))
    }

    fn ready(&self) -> Option<Value> {
        self.get(&format!("ready:{SESSION}"))
    }

    fn get(&self, key: &str) -> Option<Value> {
        self.inner
            .store
            .lock()
            .unwrap()
            .get(&(NAMESPACE.to_owned(), key.to_owned()))
            .cloned()
    }
}

impl Host for ClearHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if (service, method) == (services::HTTP, "request") && input["method"] == "DELETE" {
            self.delete_state
                .lock()
                .unwrap()
                .push((self.ready(), self.instance()));
        }
        if (service, method) == (services::HTTP, "request")
            && input["method"] == "PUT"
            && let Some(path) = self.snapshot_on_stop.lock().unwrap().take()
        {
            self.inner.set_http_json(
                "GET",
                &path,
                200,
                json!({"type":"sync", "metadata":[format!("{path}/saved")]}),
            );
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.inner.emit(topic, data)
    }

    fn log(&self, level: &str, message: &str) {
        self.inner.log(level, message);
    }

    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }
}

#[tokio::test]
async fn clear_discards_readiness_before_delete_but_keeps_activity_until_success() {
    let host = ClearHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host.inner, &gate, SESSION).await;
    host.inner.mock_stopped_without_snapshots(&name, CREATED_AT);
    let instance_path = format!("/1.0/instances/{name}");
    host.inner
        .push_http_once("DELETE", &instance_path, 500, "delete failed");

    let req = json!({"session_id": SESSION});
    assert!(host.ready().is_some(), "ensure must record readiness");
    let activity = host.instance().unwrap();

    let failure = api::dispatch(&host, &gate, SERVICE, "clear", req.clone())
        .await
        .unwrap_err();
    assert!(failure.message.contains("delete failed"), "{failure:?}");
    assert_eq!(host.ready(), None);
    assert_eq!(host.instance(), Some(activity.clone()));

    for expect_http in [true, false] {
        let before = host.inner.http_calls.lock().unwrap().len();
        let cleared: ClearRes = decode(
            api::dispatch(&host, &gate, SERVICE, "clear", req.clone())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(cleared.cleared);
        assert_eq!(cleared.session_id, SESSION);
        assert_eq!(host.ready(), None);
        assert_eq!(host.instance(), None);
        assert_eq!(
            host.inner.http_calls.lock().unwrap().len() > before,
            expect_http
        );
    }
    assert_eq!(
        *host.delete_state.lock().unwrap(),
        vec![(None, Some(activity.clone())), (None, Some(activity))]
    );
}

mod teardown;
