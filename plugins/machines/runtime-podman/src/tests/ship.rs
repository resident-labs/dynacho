use std::collections::BTreeMap;

use super::{FakeHost, block_on};
use crate::api::BoxRecord;
use crate::launch::BoxState;
use crate::customizer::BoxPluginSpec;
use crate::ship::{ship_plugin_files, ship_script, source_path};

#[test]
fn a_shipped_plugin_lands_in_the_box_through_one_exec() {
    let script = ship_script("nacho-box-s1", "/box/state/plugins/dyna_link_client.wasm").unwrap();
    assert_eq!(
        script,
        "base64 -d | podman exec -i 'nacho-box-s1' sh -c 'mkdir -p '\\''/box/state/plugins'\\'' && cat > '\\''/box/state/plugins/dyna_link_client.wasm.tmp'\\'' && mv '\\''/box/state/plugins/dyna_link_client.wasm.tmp'\\'' '\\''/box/state/plugins/dyna_link_client.wasm'\\'''"
    );
}

#[test]
fn a_shipped_plugin_lands_under_the_box_state_plugins_dir() {
    let shipped = BoxPluginSpec {
        wasm_path: String::new(),
        host_path: Some("dyna_link_client.wasm".to_owned()),
        configure_service: None,
        configure_method: None,
        configure_payload: serde_json::Value::Null,
    };
    assert_eq!(
        shipped.dest().as_deref(),
        Some("/box/state/plugins/dyna_link_client.wasm")
    );
    let named = BoxPluginSpec {
        wasm_path: "/usr/local/lib/dynacho/x.wasm".to_owned(),
        ..shipped.clone()
    };
    assert_eq!(
        named.dest().as_deref(),
        Some("/usr/local/lib/dynacho/x.wasm")
    );
    let bare = BoxPluginSpec {
        wasm_path: String::new(),
        host_path: None,
        ..shipped
    };
    assert_eq!(bare.dest(), None);
}

#[test]
fn a_shipped_plugin_needs_an_absolute_destination() {
    let err = ship_script("c", "dyna_link_client.wasm").unwrap_err();
    assert_eq!(err.code, "invalid_customization");
}

#[test]
fn a_host_path_is_a_file_name_beside_the_binary_or_in_plugins_dir() {
    assert_eq!(
        source_path("../etc/passwd", None).unwrap_err().code,
        "invalid_customization"
    );
    assert_eq!(
        source_path("a/b.wasm", None).unwrap_err().code,
        "invalid_customization"
    );
    assert_eq!(
        source_path("", None).unwrap_err().code,
        "invalid_customization"
    );
    let path = source_path("dyna_link_client.wasm", None).unwrap();
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        "dyna_link_client.wasm"
    );
    let custom = source_path("dyna_link_client.wasm", Some("/opt/nacho/plugins")).unwrap();
    assert_eq!(
        custom,
        std::path::PathBuf::from("/opt/nacho/plugins/dyna_link_client.wasm")
    );
}

#[test]
fn a_running_box_is_shipped_to_again_only_when_the_file_beside_the_binary_changes() {
    let name = "dyna_link_client_ship_test.wasm";
    let path = source_path(name, None).unwrap();
    std::fs::write(&path, b"one").unwrap();
    let plugin = BoxPluginSpec {
        wasm_path: String::new(),
        host_path: Some(name.to_owned()),
        configure_service: None,
        configure_method: None,
        configure_payload: serde_json::Value::Null,
    };
    let host = FakeHost::default();
    let mut record = BoxRecord {
        session_id: "s1".to_owned(),
        host_id: "h1".to_owned(),
        container_name: "nacho-box-s1".to_owned(),
        volume_name: "vol-s1".to_owned(),
        reservation_id: "r1".to_owned(),
        token: "t".to_owned(),
        remote_port: 1,
        local_port: 2,
        proxy_local_port: None,
        proxy_remote_port: None,
        extra_forwards: BTreeMap::new(),
        workspace_bound: false,
        state: BoxState::default(),
        launched_at_ms: 0,
        shipped: BTreeMap::new(),
    };
    let execs = || host.exec_calls.lock().unwrap().len();
    let wake = |record: &mut BoxRecord, started_by_us| {
        block_on(ship_plugin_files(
            &host,
            record,
            std::slice::from_ref(&plugin),
            None,
            started_by_us,
        ))
        .unwrap()
    };
    assert!(wake(&mut record, false));
    assert_eq!(execs(), 1);
    let first_sha = record.shipped[name].clone();
    assert!(!wake(&mut record, false));
    assert_eq!(execs(), 1);
    std::fs::write(&path, b"two").unwrap();
    assert!(wake(&mut record, false));
    assert_eq!(execs(), 2);
    assert_ne!(record.shipped[name], first_sha);
    assert!(wake(&mut record, true));
    assert_eq!(execs(), 3);
    std::fs::remove_file(&path).unwrap();
}
