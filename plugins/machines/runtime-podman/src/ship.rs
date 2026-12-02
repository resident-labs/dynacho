use std::path::{Path, PathBuf};

use base64::Engine as _;
use dyna_compute_hosts_contracts::HostExecRes;
use sha2::{Digest, Sha256};

use crate::api::BoxRecord;
use crate::customizer::BoxPluginSpec;
use crate::host::{Host, HostError};
use crate::podman::{host_exec, shell_quote};

pub(crate) async fn ship_plugin_files<H: Host>(
    host: &H,
    record: &mut BoxRecord,
    plugins: &[BoxPluginSpec],
    plugins_dir: Option<&str>,
    started_by_us: bool,
) -> Result<bool, HostError> {
    let mut changed = false;
    for plugin in plugins {
        let Some(name) = plugin.host_path.as_deref() else {
            continue;
        };
        let bytes = read_source(name, plugins_dir)?;
        let sha = sha256_hex(&bytes);
        if !started_by_us && record.shipped.get(name) == Some(&sha) {
            continue;
        }
        ship_one(
            host,
            &record.host_id,
            &record.container_name,
            plugin,
            &bytes,
        )
        .await?;
        record.shipped.insert(name.to_owned(), sha);
        changed = true;
    }
    Ok(changed)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn read_source(name: &str, plugins_dir: Option<&str>) -> Result<Vec<u8>, HostError> {
    let source = source_path(name, plugins_dir)?;
    std::fs::read(&source).map_err(|err| {
        HostError::new(
            "plugin_file_missing",
            format!("{name} is not beside the host binary or in plugins_dir: {err}"),
        )
    })
}

async fn ship_one<H: Host>(
    host: &H,
    host_id: &str,
    container: &str,
    plugin: &BoxPluginSpec,
    bytes: &[u8],
) -> Result<(), HostError> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let dest = plugin.dest().ok_or_else(|| {
        HostError::new("invalid_customization", "a shipped plugin has no wasm_path")
    })?;
    let script = ship_script(container, &dest)?;
    let res: HostExecRes = host_exec(
        host,
        host_id,
        vec!["sh".to_owned(), "-c".to_owned(), script.clone()],
        Some(encoded),
    )
    .await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "plugin_ship_failed",
            format!(
                "shipping {} into {container} exited {}: {}",
                plugin.host_path.as_deref().unwrap_or_default(),
                res.exit_code,
                res.stderr.trim()
            ),
        ));
    }
    Ok(())
}

pub(crate) fn source_path(name: &str, plugins_dir: Option<&str>) -> Result<PathBuf, HostError> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(HostError::new(
            "invalid_customization",
            "a plugin's host_path is a file name beside the host binary or in plugins_dir",
        ));
    }
    if let Some(dir) = plugins_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir).join(name));
    }
    let exe =
        std::env::current_exe().map_err(|err| HostError::new("current_exe", err.to_string()))?;
    let dir = exe
        .parent()
        .ok_or_else(|| HostError::new("current_exe", "the host binary has no directory"))?;
    Ok(dir.join(name))
}

pub(crate) fn ship_script(container: &str, dest: &str) -> Result<String, HostError> {
    let dest_path = Path::new(dest);
    if !dest_path.is_absolute() {
        return Err(HostError::new(
            "invalid_customization",
            "a shipped plugin's wasm_path is absolute, inside the box",
        ));
    }
    let dir = dest_path.parent().unwrap_or(Path::new("/"));
    let tmp = format!("{dest}.tmp");
    let inner = format!(
        "mkdir -p {} && cat > {} && mv {} {}",
        shell_quote(&dir.to_string_lossy()),
        shell_quote(&tmp),
        shell_quote(&tmp),
        shell_quote(dest)
    );
    Ok(format!(
        "base64 -d | podman exec -i {} sh -c {}",
        shell_quote(container),
        shell_quote(&inner)
    ))
}
