use serde_json::json;

use super::{FakeHost, call, turn_input};

const DISABLE: &str = "/service/service.kernel_control/disable_plugin";
const SAMPLE_DISABLED: [&str; 2] = ["nacho.orchestration", "nacho.swarm"];

fn disabled(host: &FakeHost, session_id: &str) -> Vec<String> {
    let suffix = format!("/sessions/{session_id}{DISABLE}");
    host.http_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req.url.ends_with(&suffix))
        .filter_map(|req| {
            let body: serde_json::Value = serde_json::from_str(req.body.as_deref()?).ok()?;
            body.get("plugin_id")?.as_str().map(str::to_owned)
        })
        .collect()
}

fn configure_disabled(host: &FakeHost, plugins: &[&str]) {
    call(
        host,
        "configure",
        json!({
            "image": "localhost/nacho-box:latest",
            "cpu_milli": 2000,
            "memory_mb": 4096,
            "pids_limit": 512,
            "disabled_plugins": plugins
        }),
    )
    .expect("configure");
}

#[test]
fn stock_default_config_disables_no_plugins_in_the_box() {
    let host = FakeHost::default();
    call(&host, "run_turn", turn_input("s-stock", None)).expect("wake");
    assert!(disabled(&host, "s-stock").is_empty());
}

#[test]
fn configured_and_customized_disabled_plugins_are_disabled_on_every_wake() {
    let host = FakeHost::default();
    configure_disabled(&host, &["nacho.orchestration"]);
    call(
        &host,
        "register_customizer",
        json!({
            "plugin_id": "test.customizer",
            "service": "service.test_customizer",
            "method": "customize"
        }),
    )
    .expect("register customizer");
    *host.customizer_reply.lock().unwrap() = Some(json!({
        "disabled_plugins": ["nacho.orchestration", "nacho.swarm"]
    }));

    call(&host, "run_turn", turn_input("s-tools", None)).expect("wake");
    assert_eq!(disabled(&host, "s-tools"), SAMPLE_DISABLED);
    let urls: Vec<String> = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .map(|req| req.url.clone())
        .collect();
    let disable = urls
        .iter()
        .position(|url| url.ends_with(DISABLE))
        .expect("disable");
    let bind = urls
        .iter()
        .position(|url| url.ends_with("/service/service.projects/bind_session"))
        .expect("bind");
    assert!(disable < bind);

    host.http_calls.lock().unwrap().clear();
    call(&host, "run_turn", turn_input("s-tools", None)).expect("second wake");
    assert_eq!(disabled(&host, "s-tools"), SAMPLE_DISABLED);
}

#[test]
fn a_plugin_the_box_lacks_counts_as_disabled() {
    let host = FakeHost::default();
    configure_disabled(&host, &SAMPLE_DISABLED);
    *host.disable_reply.lock().unwrap() = Some((
        "nacho.swarm".to_owned(),
        404,
        json!({ "error": "plugin 'nacho.swarm' not found" }).to_string(),
    ));
    call(&host, "run_turn", turn_input("s-lack", None)).expect("wake");
    assert_eq!(disabled(&host, "s-lack"), SAMPLE_DISABLED);
}

#[test]
fn any_other_disable_answer_fails_the_wake() {
    for (status, body) in [
        (
            404,
            json!({ "error": "service 'service.kernel_control' not found" }).to_string(),
        ),
        (500, "boom".to_owned()),
    ] {
        let host = FakeHost::default();
        configure_disabled(&host, &SAMPLE_DISABLED);
        *host.disable_reply.lock().unwrap() =
            Some(("nacho.orchestration".to_owned(), status, body));
        let err = call(&host, "run_turn", turn_input("s-down", None)).expect_err("wake fails");
        assert_eq!(err.code, "podman_http");
        assert!(
            host.stream_calls
                .lock()
                .unwrap()
                .iter()
                .all(|req| !req.url.contains("/sessions/s-down/"))
        );
    }
}
