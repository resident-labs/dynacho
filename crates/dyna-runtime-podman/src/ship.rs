use std::path::{Path, PathBuf};

use base64::Engine as _;
use dyna_compute_hosts_contracts::HostExecRes;

use crate::customizer::BoxPluginSpec;
use crate::host::{Host, HostError};
use crate::podman::{host_exec, shell_quote};

pub(crate) async fn ship_plugin_files<H: Host>(
    host: &H,
    host_id: &str,
    container: &str,
    plugins: &[BoxPluginSpec],
) -> Result<(), HostError> {
    for plugin in plugins {
        if plugin.host_path.is_some() {
            ship_one(host, host_id, container, plugin).await?;
        }
    }
    Ok(())
}

async fn ship_one<H: Host>(
    host: &H,
    host_id: &str,
    container: &str,
    plugin: &BoxPluginSpec,
) -> Result<(), HostError> {
    let source = source_path(plugin.host_path.as_deref().unwrap_or_default())?;
    let bytes = std::fs::read(&source).map_err(|err| {
        HostError::new(
            "plugin_file_missing",
            format!(
                "{} is not beside the dynacho-host binary: {err}",
                source.display()
            ),
        )
    })?;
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

fn source_path(name: &str) -> Result<PathBuf, HostError> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(HostError::new(
            "invalid_customization",
            "a plugin's host_path is a file name beside the dynacho-host binary",
        ));
    }
    let exe =
        std::env::current_exe().map_err(|err| HostError::new("current_exe", err.to_string()))?;
    let dir = exe
        .parent()
        .ok_or_else(|| HostError::new("current_exe", "the dynacho-host binary has no directory"))?;
    Ok(dir.join(name))
}

fn ship_script(container: &str, dest: &str) -> Result<String, HostError> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shipped_plugin_lands_in_the_box_through_one_exec() {
        let script =
            ship_script("nacho-box-s1", "/box/state/plugins/dyna_link_client.wasm").unwrap();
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
}
