use std::path::{Path, PathBuf};

use nacho_kernel::{Kernel, KernelError, Payload, PluginState};

/// Plugins the host runs only as wasm, loaded from the plugins directory. Their native mount does not exist,
/// so a persisted or hot-loaded wasm never meets a second form of the same plugin.
pub(crate) const WASM_PLUGINS: [&str; 1] = ["dyna.ui"];

/// Loads every `*.wasm` in `dir` with the kernel's own load call, replacing whatever Nacho's persisted set restored,
/// without writing a persisted record. A file that does not load is reported and skipped. Returns the ids loaded.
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

/// Names each wasm plugin that is not active, so a host that boots without its UI says why.
pub(crate) fn report_missing(kernel: &Kernel, dir: &Path) {
    let status = kernel.status();
    for id in WASM_PLUGINS {
        let active = status
            .plugins
            .iter()
            .any(|p| p.id == id && p.state == PluginState::Active);
        if !active {
            eprintln!(
                "warning: wasm plugin {id} is not active; put its .wasm in {} to load it",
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
