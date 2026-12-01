use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::http::HttpResponse;
use serde_json::json;

use crate::tests::gate::{api_call, rig};

#[tokio::test]
async fn every_gate_request_carries_a_user_agent() {
    let (state, host) = rig().await;
    let agents: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&agents);
    host.set_http_hook(Arc::new(move |req| {
        log.lock()
            .unwrap()
            .push(req.headers.get("User-Agent").cloned());
        Some(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: r#"{"user":{"login":"owner-account"}}"#.to_owned(),
        })
    }));
    api_call(
        (&state, &host),
        ("root1", "room1"),
        json!({ "method": "GET", "path": "/repos/owner/repo/pulls" }),
    )
    .await
    .unwrap();
    let seen = agents.lock().unwrap();
    assert!(!seen.is_empty());
    assert!(
        seen.iter()
            .all(|agent| agent.as_deref() == Some("dyna-github"))
    );
}
