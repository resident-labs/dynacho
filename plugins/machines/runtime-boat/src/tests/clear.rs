use nacho_contracts::agent::ClearRes;

use super::*;

fn recorded_vm() -> (FakeHost, api::VmRecord) {
    let host = FakeHost::default();
    configure_host(&host);
    let vm = api::VmRecord {
        session_id: "s-clear".to_owned(),
        sandbox_id: "bx_clear".to_owned(),
        instance_type: "default".to_owned(),
        awake: true,
        last_active_ms: 0,
    };
    run(api::save_vm(&host, &Gate::default(), &vm)).unwrap();
    (host, vm)
}

#[test]
fn clear_retains_record_on_delete_error_and_retries_when_already_gone() {
    let (host, vm) = recorded_vm();
    let path = "/sandboxes/bx_clear";
    let req = json!({ "session_id": vm.session_id });
    for status in [300, 503] {
        let body = json!({ "error": "not deleted" });
        host.set_http("DELETE", path, status, body.clone());

        let err = call(&host, "clear", req.clone()).unwrap_err();
        assert_eq!(err.code, "boat_http");
        assert_eq!(
            err.message,
            format!("boat API {path} returned HTTP {status}: {body}")
        );
        assert_eq!(
            run(api::load_vm(&host, &vm.session_id)).unwrap().as_ref(),
            Some(&vm)
        );
    }

    host.set_http("DELETE", path, 404, Value::Null);
    let cleared: ClearRes = decode(call(&host, "clear", req).unwrap()).unwrap();
    assert!(cleared.cleared);
    assert!(run(api::load_vm(&host, &vm.session_id)).unwrap().is_none());
    let calls = host.http_calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(
        calls
            .iter()
            .all(|req| req.method == "DELETE" && req.url.ends_with(path))
    );
}

#[test]
fn clear_retains_record_when_disconnected() {
    let (host, vm) = recorded_vm();
    call(&host, "disconnect", Value::Null).unwrap();

    let err = call(&host, "clear", json!({ "session_id": vm.session_id })).unwrap_err();
    assert_eq!(err.code, "boat_unconfigured");
    assert_eq!(run(api::load_vm(&host, &vm.session_id)).unwrap(), Some(vm));
    assert!(host.http_calls.lock().unwrap().is_empty());
}

#[test]
fn clear_without_a_record_succeeds_even_when_disconnected() {
    let host = FakeHost::default();
    let req = json!({ "session_id": "s-missing" });
    let cleared: ClearRes = decode(call(&host, "clear", req).unwrap()).unwrap();
    assert!(cleared.cleared);
    assert!(host.http_calls.lock().unwrap().is_empty());
}
