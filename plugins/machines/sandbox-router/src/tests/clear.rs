use super::*;

#[test]
fn backend_clear_error_retains_pin_and_does_not_settle_usage() {
    let host = FakeHost::default();
    let base_ms = 1_764_633_600_000;
    *host.now_ms.lock().unwrap() = base_ms;
    host.add_runtime("incus", "service.runtime.incus", RuntimeReadiness::Ready);
    let request = json!({ "session_id": "s-clear" });
    call(&host, METHOD_SANDBOX_ENSURE, request.clone()).unwrap();
    let before: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert_eq!(before.len(), 1);

    *host.now_ms.lock().unwrap() = base_ms + 10_000;
    let error = HostError::new("delete_failed", "backend refused deletion");
    *host.clear_failure.lock().unwrap() = Some(error.clone());
    assert_eq!(call(&host, "clear", request.clone()).unwrap_err(), error);
    let after: Vec<PinRecord> = decode(call(&host, "list_pins", Value::Null).unwrap()).unwrap();
    assert_eq!(before, after);
    assert_eq!(call(&host, "get_usage", Value::Null).unwrap(), json!({}));

    *host.clear_failure.lock().unwrap() = None;
    assert_eq!(
        call(&host, "clear", request.clone()).unwrap()["cleared"],
        true
    );
    assert_eq!(call(&host, "list_pins", Value::Null).unwrap(), json!([]));
    let usage: BTreeMap<String, MonthlyUsage> =
        decode(call(&host, "get_usage", Value::Null).unwrap()).unwrap();
    assert_eq!(
        usage[&format!("{}:incus", year_month_utc(base_ms))].active_secs,
        10
    );
    let calls = host.calls.lock().unwrap();
    let clears: Vec<_> = calls
        .iter()
        .filter(|(_, method, _)| method == "clear")
        .collect();
    let expected = (
        "service.runtime.incus".to_owned(),
        "clear".to_owned(),
        request,
    );
    assert_eq!(clears, [&expected, &expected]);
}
