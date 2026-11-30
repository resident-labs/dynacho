use serde_json::{Value, json};

use super::{FakeHost, SweepHost, block_on, call, turn_input};
use crate::api;
use crate::host::Gate;
use crate::podman;

const SESSION_AGE_MS: u64 = 20 * 60 * 1000;

fn launching_record(session: &str, container: &str, launched_at_ms: u64) -> Value {
    json!({
        "session_id": session,
        "host_id": "arch",
        "container_name": container,
        "volume_name": container,
        "reservation_id": format!("podman:{session}"),
        "token": "tok",
        "remote_port": 0,
        "local_port": 0,
        "state": "launching",
        "launched_at_ms": launched_at_ms
    })
}

fn sweep_host(clock_ms: u64) -> SweepHost {
    let host = SweepHost::default();
    host.store.lock().unwrap().insert(
        ("runtime_podman".to_owned(), "instance_id".to_owned()),
        json!("inst-ours"),
    );
    *host.clock_ms.lock().unwrap() = clock_ms;
    host
}

fn put_record(host: &SweepHost, session: &str, record: Value) {
    host.store.lock().unwrap().insert(
        ("runtime_podman".to_owned(), format!("box:{session}")),
        record,
    );
}

fn has_record(host: &SweepHost, session: &str) -> bool {
    host.store
        .lock()
        .unwrap()
        .contains_key(&("runtime_podman".to_owned(), format!("box:{session}")))
}

fn removed_containers(host: &SweepHost) -> Vec<String> {
    host.exec_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, argv)| argv.get(1).map(String::as_str) == Some("rm"))
        .filter_map(|(_, argv)| argv.last().cloned())
        .collect()
}

#[test]
fn write_ahead_record_exists_when_the_wake_fails_after_podman_run_and_is_cleared() {
    let host = FakeHost::default();
    *host.fail_status_count.lock().unwrap() = 100;
    let err = call(&host, "run_turn", turn_input("s-crash", None)).expect_err("wake fails");
    assert_eq!(err.code, "podman_not_ready");
    let key = ("runtime_podman".to_owned(), "box:s-crash".to_owned());
    assert!(!host.store.lock().unwrap().contains_key(&key));

    *host.fail_status_count.lock().unwrap() = 0;
    call(&host, "run_turn", turn_input("s-crash", None)).expect("recovered");
    let stored = host
        .store
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
        .expect("record");
    assert_eq!(stored["state"], json!("ready"));
    assert_eq!(
        stored["container_name"],
        json!(podman::container_name("s-crash"))
    );
}

#[test]
fn sweep_lists_containers_before_records_so_a_new_launch_is_not_reclaimed() {
    let host = sweep_host(SESSION_AGE_MS);
    *host.ps_stdout.lock().unwrap() = "nacho-box-new\tses-new\tinst-ours\n".to_owned();
    host.records_after_ps.lock().unwrap().push((
        "box:ses-new".to_owned(),
        launching_record("ses-new", "nacho-box-new", SESSION_AGE_MS),
    ));

    block_on(api::mount(&host, &Gate::default())).unwrap();

    assert!(removed_containers(&host).is_empty());
    assert!(has_record(&host, "ses-new"));
}

#[test]
fn launching_record_with_a_container_is_left_alone_and_one_without_is_cleared_after_the_grace() {
    let host = sweep_host(SESSION_AGE_MS);
    put_record(
        &host,
        "ses-alive",
        launching_record("ses-alive", "nacho-box-alive", 0),
    );
    put_record(
        &host,
        "ses-gone",
        launching_record("ses-gone", "nacho-box-gone", 0),
    );
    *host.ps_stdout.lock().unwrap() = concat!(
        "nacho-box-alive\tses-alive\tinst-ours\n",
        "nacho-box-orphan\tses-orphan\tinst-ours\n",
    )
    .to_owned();

    block_on(api::mount(&host, &Gate::default())).unwrap();

    assert_eq!(
        removed_containers(&host),
        vec!["nacho-box-orphan".to_owned()]
    );
    let store = host.store.lock().unwrap();
    let alive = store
        .get(&("runtime_podman".to_owned(), "box:ses-alive".to_owned()))
        .expect("record kept");
    assert_eq!(alive["state"], json!("launching"));
    assert!(!store.contains_key(&("runtime_podman".to_owned(), "box:ses-gone".to_owned())));
}

#[test]
fn fresh_launching_record_without_a_container_is_kept() {
    let host = sweep_host(SESSION_AGE_MS);
    put_record(
        &host,
        "ses-fresh",
        launching_record(
            "ses-fresh",
            "nacho-box-fresh",
            SESSION_AGE_MS - 5 * 60 * 1000,
        ),
    );

    block_on(api::mount(&host, &Gate::default())).unwrap();

    assert!(has_record(&host, "ses-fresh"));
}

#[test]
fn a_second_write_ahead_for_the_same_session_conflicts() {
    let host = FakeHost::default();
    let plan = crate::launch::LaunchPlan {
        session_id: "s-twice".to_owned(),
        reservation: serde_json::from_value(json!({
            "reservation_id": "podman:s-twice",
            "host_id": "arch",
            "cpu_milli": 2000,
            "memory_mb": 4096
        }))
        .unwrap(),
        ssh_target: None,
        name: "nacho-box-twice".to_owned(),
        owner_id: "inst-ours".to_owned(),
        token: "tok".to_owned(),
    };
    let gate = Gate::default();
    block_on(crate::launch::write_ahead_launching(&host, &gate, &plan)).expect("first write-ahead");
    let err = block_on(crate::launch::write_ahead_launching(&host, &gate, &plan)).unwrap_err();
    assert_eq!(err.code, "box_launch_conflict");
}

#[test]
fn a_wake_that_loses_the_write_ahead_race_does_not_release_the_winners_reservation() {
    let host = FakeHost::default();
    *host.record_on_reserve.lock().unwrap() = Some((
        "box:s-race".to_owned(),
        launching_record("s-race", "nacho-box-winner", 0),
    ));
    let err = call(&host, "run_turn", turn_input("s-race", None)).expect_err("loses the race");
    assert_eq!(err.code, "box_launch_conflict");
    assert!(host.released.lock().unwrap().is_empty());
}

#[test]
fn adopting_a_launching_record_restarts_its_grace_period() {
    let host = sweep_host(SESSION_AGE_MS);
    put_record(
        &host,
        "ses-adopt",
        launching_record("ses-adopt", "nacho-box-adopt", 0),
    );
    block_on(crate::launch::refresh_launching(&host, &Gate::default(), "ses-adopt")).unwrap();
    let store = host.store.lock().unwrap();
    let record = store
        .get(&("runtime_podman".to_owned(), "box:ses-adopt".to_owned()))
        .expect("record kept");
    assert_eq!(record["state"], json!("launching"));
    assert_eq!(record["launched_at_ms"], json!(SESSION_AGE_MS));
}

#[test]
fn an_adopted_launching_record_survives_a_sweep_inside_the_new_grace_window() {
    let host = sweep_host(SESSION_AGE_MS);
    put_record(
        &host,
        "ses-adopt",
        launching_record("ses-adopt", "nacho-box-adopt", 0),
    );
    block_on(crate::launch::refresh_launching(&host, &Gate::default(), "ses-adopt")).unwrap();

    block_on(api::mount(&host, &Gate::default())).unwrap();

    assert!(has_record(&host, "ses-adopt"));
}
