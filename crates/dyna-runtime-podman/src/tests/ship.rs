use crate::customizer::BoxPluginSpec;
use crate::ship::{ship_script, source_path};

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
fn a_host_path_is_a_file_name_beside_the_binary() {
    assert_eq!(
        source_path("../etc/passwd").unwrap_err().code,
        "invalid_customization"
    );
    assert_eq!(
        source_path("a/b.wasm").unwrap_err().code,
        "invalid_customization"
    );
    assert_eq!(source_path("").unwrap_err().code, "invalid_customization");
    let path = source_path("dyna_link_client.wasm").unwrap();
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        "dyna_link_client.wasm"
    );
}
