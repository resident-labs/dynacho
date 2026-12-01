use std::path::{Path, PathBuf};

use nacho_contracts::protocol::PersistedPluginsRes;
use nacho_contracts::services;
use nacho_kernel::{Kernel, KernelError, Payload, PluginState};
use serde_json::json;

pub(crate) const WASM_PLUGINS: [&str; 3] = ["dyna.home", "dyna.ui", "dyna.rooms-ui"];

pub(crate) async fn load_wasm_dir(kernel: &Kernel, dir: &Path) -> Vec<String> {
    let mut ids = Vec::new();
    for path in wasm_files(dir) {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("warning: cannot read {}: {error}", path.display());
                continue;
            }
        };
        let loaded = match kernel.load_bytes(&bytes, Payload::empty()).await {
            Err(KernelError::AlreadyRegistered(id)) => {
                kernel.reload_bytes(&id, &bytes, None).await.map(|()| id)
            }
            other => other,
        };
        match loaded {
            Ok(id) => ids.push(id),
            Err(error) => eprintln!("warning: cannot load plugin {}: {error}", path.display()),
        }
    }
    ids
}

pub(crate) async fn settle_wasm_sources(kernel: &Kernel, loaded: Vec<String>) -> Vec<String> {
    let (listed, stray): (Vec<String>, Vec<String>) = loaded
        .into_iter()
        .partition(|id| WASM_PLUGINS.contains(&id.as_str()));
    for id in &stray {
        eprintln!("warning: {id} is mounted natively, so its .wasm in the plugins directory is ignored");
        let _ = kernel.unload(id).await;
    }
    for id in persisted_ids(kernel).await {
        if WASM_PLUGINS.contains(&id.as_str()) && !listed.contains(&id) {
            eprintln!(
                "warning: {id} runs from its saved copy; put its .wasm in the plugins directory"
            );
            continue;
        }
        if !listed.contains(&id) {
            let _ = kernel.unload(&id).await;
        }
        forget_saved_copy(kernel, &id).await;
    }
    listed
}

async fn forget_saved_copy(kernel: &Kernel, id: &str) {
    if let Ok(input) = Payload::json(&json!({ "plugin_id": id })) {
        let _ = kernel
            .call_service(services::KERNEL_CONTROL, "revert_plugin", input)
            .await;
    }
}

async fn persisted_ids(kernel: &Kernel) -> Vec<String> {
    let Ok(output) = kernel
        .call_service(services::KERNEL_CONTROL, "list_persisted", Payload::empty())
        .await
    else {
        return Vec::new();
    };
    output
        .parse_json::<PersistedPluginsRes>()
        .map(|res| res.plugins.into_iter().map(|p| p.plugin_id).collect())
        .unwrap_or_default()
}

pub(crate) fn report_missing(kernel: &Kernel, dir: &Path) {
    let status = kernel.status();
    for id in WASM_PLUGINS {
        let active = status
            .plugins
            .iter()
            .any(|p| p.id == id && p.state == PluginState::Active);
        if !active {
            eprintln!(
                "warning: wasm plugin {id} is not active (missing, failed or disabled); its .wasm goes in {}",
                dir.display()
            );
        }
    }
}

fn wasm_files(dir: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            eprintln!("warning: cannot read plugins directory {}: {error}", dir.display());
            return Vec::new();
        }
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "wasm"))
        .collect();
    files.sort();
    files
}
