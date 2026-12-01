use super::{FakeHost, call, turn_input};
use crate::manifest::REPLACED_NACHO_PLUGINS;

const DISABLE: &str = "/service/service.kernel_control/disable_plugin";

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

#[test]
fn every_wake_disables_the_replaced_nacho_plugins_in_the_box() {
    let host = FakeHost::default();
    call(&host, "run_turn", turn_input("s-tools", None)).expect("wake");
    assert_eq!(disabled(&host, "s-tools"), REPLACED_NACHO_PLUGINS);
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
    assert_eq!(disabled(&host, "s-tools"), REPLACED_NACHO_PLUGINS);
}

#[test]
fn a_failed_disable_fails_the_wake() {
    let host = FakeHost::default();
    *host.disable_status.lock().unwrap() = Some(500);
    let err = call(&host, "run_turn", turn_input("s-tools-down", None)).expect_err("wake fails");
    assert_eq!(err.code, "podman_http");
    assert!(
        !host
            .stream_calls
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.url.contains("/sessions/s-tools-down/"))
    );
}
