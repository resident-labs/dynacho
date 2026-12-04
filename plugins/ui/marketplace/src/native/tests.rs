use serde_json::{Value, json};

use super::project_catalog;

#[test]
fn a_verified_index_projects_only_display_fields() -> Result<(), nacho_kernel::KernelError> {
    let plugin = json!({
        "id": "plugin.example",
        "name": "Example",
        "version": "1.0.0",
        "summary": "An example plugin",
        "category": "ui",
        "source_url": "https://example.invalid/source"
    });
    let mut index_plugin = plugin.clone();
    index_plugin["wasm_url"] = json!("https://example.invalid/plugin.wasm");
    index_plugin["auth_wasm_url"] = json!("https://example.invalid/private.wasm");
    index_plugin["sha256"] = json!("artifact checksum");
    let bundle = json!({
        "id": "bundle.example",
        "name": "Example bundle",
        "version": "2.0.0",
        "summary": "A set of plugins",
        "category": "ui",
        "plugins": ["plugin.example"]
    });
    let mut expected_bundle = bundle.clone();
    expected_bundle["source_url"] = json!("");
    let index = json!({
        "repo": { "auth": { "methods": ["example"] } },
        "signature": "index signature",
        "bundles_signature": "bundles signature",
        "plugins": [index_plugin],
        "bundles": [bundle]
    });
    let actual: Value = project_catalog(index)?.parse_json()?;
    assert_eq!(
        actual,
        json!({ "plugins": [plugin], "bundles": [expected_bundle] })
    );
    Ok(())
}
