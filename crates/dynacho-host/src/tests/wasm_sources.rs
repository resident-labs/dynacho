use std::path::{Path, PathBuf};

use nacho_contracts::services;
use nacho_kernel::{Payload, PluginState};
use serde_json::{Value, json};

use crate::boot::DynachoHost;
use crate::config::{HostFileConfig, ResolvedConfig, ServeArgs};

fn data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dynacho-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config_in(dir: &Path) -> ResolvedConfig {
    let args = ServeArgs {
        data_dir: Some(dir.to_path_buf()),
        ..ServeArgs::default()
    };
    let mut config = ResolvedConfig::resolve(&args, HostFileConfig::default(), None).unwrap();
    config.plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    config
}

async fn control(host: &DynachoHost, method: &str, input: Value) -> Value {
    host.kernel
        .call_service(services::KERNEL_CONTROL, method, Payload::json(&input).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn persisted(host: &DynachoHost) -> Vec<String> {
    control(host, "list_persisted", Value::Null).await["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["plugin_id"].as_str().unwrap().to_owned())
        .collect()
}

fn active(host: &DynachoHost) -> Vec<String> {
    host.kernel
        .status()
        .plugins
        .into_iter()
        .filter(|p| p.state == PluginState::Active)
        .map(|p| p.id)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persisted_copy_with_no_file_in_the_plugins_dir_is_dropped_at_boot() {
    let dir = data_dir("persisted-drop");
    let config = config_in(&dir);
    {
        let host = DynachoHost::boot(&config).await.unwrap();
        let record = json!({
            "namespace": "kernel_wasm",
            "key": "dyna.compute-hosts",
            "value": {
                "plugin_id": "dyna.compute-hosts",
                "wasm_base64": "AAAA",
                "sha256": "0",
                "size_bytes": 3
            }
        });
        host.kernel
            .call_service(services::STORAGE, "kv_put", Payload::json(&record).unwrap())
            .await
            .unwrap();
        assert_eq!(persisted(&host).await, vec!["dyna.compute-hosts".to_owned()]);
        host.shutdown().await;
    }
    let host = DynachoHost::boot(&config).await.unwrap();
    assert!(persisted(&host).await.is_empty());
    assert!(active(&host).iter().any(|id| id == "dyna.compute-hosts"));
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dyna-ui wasm build in DYNA_UI_WASM"]
async fn a_live_swap_with_no_file_in_the_plugins_dir_keeps_running_from_its_saved_copy() {
    let wasm = std::env::var("DYNA_UI_WASM").expect("DYNA_UI_WASM");
    let dir = data_dir("swap-no-file");
    let config = config_in(&dir);
    {
        let host = DynachoHost::boot(&config).await.unwrap();
        let loaded = control(&host, "load_plugin_file", json!({ "path": wasm })).await;
        assert_eq!(loaded["plugin_id"], "dyna.ui");
        assert_eq!(persisted(&host).await, vec!["dyna.ui".to_owned()]);
        host.shutdown().await;
    }
    let host = DynachoHost::boot(&config).await.unwrap();
    assert!(active(&host).iter().any(|id| id == "dyna.ui"));
    assert_eq!(persisted(&host).await, vec!["dyna.ui".to_owned()]);
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dyna-ui wasm build in DYNA_UI_WASM"]
async fn the_plugins_dir_file_stays_and_its_persisted_copy_goes_after_a_restart() {
    let wasm = std::env::var("DYNA_UI_WASM").expect("DYNA_UI_WASM");
    let dir = data_dir("swap-with-file");
    let config = config_in(&dir);
    std::fs::create_dir_all(&config.plugins_dir).unwrap();
    let installed = config.plugins_dir.join("dyna_ui_plugin.wasm");
    std::fs::copy(&wasm, &installed).unwrap();
    {
        let host = DynachoHost::boot(&config).await.unwrap();
        let path = installed.to_string_lossy().into_owned();
        let loaded = control(&host, "load_plugin_file", json!({ "path": path })).await;
        assert_eq!(loaded["reloaded"], true);
        host.shutdown().await;
    }
    let host = DynachoHost::boot(&config).await.unwrap();
    assert!(active(&host).iter().any(|id| id == "dyna.ui"));
    assert!(persisted(&host).await.is_empty());
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dyna-compute-hosts wasm build in DYNA_COMPUTE_HOSTS_WASM"]
async fn a_live_swap_of_a_native_plugin_no_longer_stops_the_next_boot() {
    let wasm = std::env::var("DYNA_COMPUTE_HOSTS_WASM").expect("DYNA_COMPUTE_HOSTS_WASM");
    let dir = data_dir("native-swap");
    let config = config_in(&dir);
    {
        let host = DynachoHost::boot(&config).await.unwrap();
        let loaded = control(&host, "load_plugin_file", json!({ "path": wasm })).await;
        assert_eq!(loaded["reloaded"], true);
        assert_eq!(persisted(&host).await, vec!["dyna.compute-hosts".to_owned()]);
        host.shutdown().await;
    }
    let host = DynachoHost::boot(&config).await.unwrap();
    assert!(active(&host).iter().any(|id| id == "dyna.compute-hosts"));
    assert!(persisted(&host).await.is_empty());
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the dyna-compute-hosts wasm build in DYNA_COMPUTE_HOSTS_WASM"]
async fn a_plugins_dir_file_for_a_native_plugin_is_ignored() {
    let wasm = std::env::var("DYNA_COMPUTE_HOSTS_WASM").expect("DYNA_COMPUTE_HOSTS_WASM");
    let dir = data_dir("native-file");
    let config = config_in(&dir);
    std::fs::create_dir_all(&config.plugins_dir).unwrap();
    std::fs::copy(&wasm, config.plugins_dir.join("dyna_compute_hosts.wasm")).unwrap();
    let host = DynachoHost::boot(&config).await.unwrap();
    assert!(active(&host).iter().any(|id| id == "dyna.compute-hosts"));
    assert!(persisted(&host).await.is_empty());
    host.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}
