use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use dyna_accounts::DynaAccountsPlugin;
use dyna_acp_providers::{AcpVendor, AgyVendor, ClaudeVendor, DynaAgentCliNativePlugin, VibeVendor};
use dyna_agents_md::DynaAgentsMdNativePlugin;
use dyna_ci::DynaCiNativePlugin;
use dyna_connect::{ConnectConfig, DynaConnectNativePlugin};
use dyna_context::DynaContextNativePlugin;
use dyna_github::DynaGithubNativePlugin;
use dyna_goals::DynaGoalsNativePlugin;
use dyna_hosts::HostsNativePlugin;
use dyna_images::DynaImagesNativePlugin;
use dyna_jobs::DynaJobsNativePlugin;
use dyna_link::DynaLinkNativePlugin;
use dyna_proxy_providers::DynaModelPoolPlugin;
use dyna_proxy_providers::http_client::{HttpTransport, PoolHttpClient};
use dyna_proxy_providers::vendor::codex::{CodexAdapter, CodexTransport};
use dyna_proxy_providers::vendor::opencode_go::{OPENCODE_GO_DEFAULT_ROOT, OpenCodeGoAdapter};
use dyna_office_preview::DynaOfficePreviewNativePlugin;
use dyna_ops::DynaOpsNativePlugin;
use dyna_profiles::DynaProfilesNativePlugin;
use dyna_prompt_diff::DynaPromptDiffNativePlugin;
use dyna_responsibilities::DynaResponsibilitiesNativePlugin;
use dyna_rooms::DynaRoomsNativePlugin;
use dyna_runtime_boat::RuntimeBoatNativePlugin;
use dyna_runtime_incus::RuntimeIncusNativePlugin;
use dyna_runtime_podman::RuntimePodmanNativePlugin;
use dyna_sandbox_router::SandboxRouterNativePlugin;
use dyna_subscriptions::DynaSubscriptionsNativePlugin;
use dyna_workflows::DynaWorkflowsNativePlugin;
use nacho_file_store_local::FileStoreLocalNativePlugin;
use nacho_kernel::{Kernel, KernelError, Payload, PluginInstance};
use nacho_media_viewer::MediaViewerNativePlugin;
use rpc_acp::RpcAcpPlugin;
use serde::Serialize;
use serde_json::json;
use thiserror::Error;

use crate::config::{ModelPoolHostConfig, PluginsConfig, ResolvedConfig};
use crate::owner_bridge::OwnerBridgePlugin;
use crate::pool_import::import_legacy_pool;
use crate::wasm_plugins::{load_wasm_dir, report_missing, settle_wasm_sources};

const RUNTIME_PODMAN_SERVICE: &str = "service.runtime.podman";
const REPLACED_NACHO_PLUGINS: [&str; 5] = [
    "nacho.orchestration",
    "nacho.swarm",
    "nacho.ui.sidebar",
    "nacho.ui.workbench",
    "nacho.plugin-devtools",
];
static EPHEMERAL_CONNECT_SEQ: AtomicU64 = AtomicU64::new(1);
static EPHEMERAL_FILES_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum BootError {
    #[error("failed to prepare data directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("kernel error: {0}")]
    Kernel(#[from] KernelError),
    #[error("model-pool store error: {0}")]
    ModelPoolStore(#[from] dyna_proxy_providers::store::StoreError),
    #[error("model-pool HTTP client error: {0}")]
    ModelPoolHttp(#[from] dyna_proxy_providers::http_client::HttpClientError),
}

pub struct DynachoHost {
    pub kernel: Kernel,
    pub rpc: Arc<RpcAcpPlugin>,
    pub owner: Arc<OwnerBridgePlugin>,
    pub connect: Arc<DynaConnectNativePlugin>,
    pub connect_port: Option<u16>,
    pub(crate) app_path: Option<PathBuf>,
    ephemeral_connect_dir: Option<PathBuf>,
    ephemeral_files_dir: Option<PathBuf>,
    mounted_ids: Vec<String>,
}

impl DynachoHost {
    pub async fn boot(config: &ResolvedConfig) -> Result<Self, BootError> {
        ensure_parent_dir(&config.nacho_db_path)?;
        Self::boot_internal(
            Some(config.nacho_db_path.as_path()),
            Some(config.model_pool_db_path.as_path()),
            Some(config.plugins_dir.as_path()),
            config.safe_mode,
            &config.plugins,
        )
        .await
    }

    pub async fn boot_in_memory(
        plugins: &PluginsConfig,
        safe_mode: bool,
    ) -> Result<Self, BootError> {
        Self::boot_internal(None, None, None, safe_mode, plugins).await
    }

    #[cfg(test)]
    pub(crate) async fn boot_in_memory_with_plugins_dir(
        plugins: &PluginsConfig,
        plugins_dir: &Path,
    ) -> Result<Self, BootError> {
        Self::boot_internal(None, None, Some(plugins_dir), false, plugins).await
    }

    #[cfg(test)]
    pub(crate) async fn boot_with_legacy_pool(
        nacho_db: &Path,
        legacy_pool_db: &Path,
        plugins: &PluginsConfig,
    ) -> Result<Self, BootError> {
        ensure_parent_dir(nacho_db)?;
        Self::boot_internal(Some(nacho_db), Some(legacy_pool_db), None, false, plugins).await
    }

    async fn boot_internal(
        nacho_db: Option<&Path>,
        legacy_pool_db: Option<&Path>,
        wasm_dir: Option<&Path>,
        safe_mode: bool,
        plugins: &PluginsConfig,
    ) -> Result<Self, BootError> {
        let (kernel, rpc) =
            nacho_host_local::boot_full_kernel_with_options(nacho_db, safe_mode).await?;
        for plugin_id in REPLACED_NACHO_PLUGINS {
            kernel.unload(plugin_id).await?;
        }
        let mut mounted_ids = Vec::new();
        if let (Some(dir), false) = (wasm_dir, safe_mode) {
            let loaded = load_wasm_dir(&kernel, dir).await;
            mounted_ids.extend(settle_wasm_sources(&kernel, loaded).await);
        }
        let (connect, ephemeral_connect_dir, ephemeral_files_dir, owner) =
            mount_all_stages(&kernel, plugins, legacy_pool_db, nacho_db, &mut mounted_ids)
                .await?;
        if let (Some(dir), false) = (wasm_dir, safe_mode) {
            report_missing(&kernel, dir);
        }
        Ok(Self {
            kernel,
            rpc,
            owner,
            connect,
            connect_port: (plugins.connect.app_port > 0).then_some(plugins.connect.app_port),
            app_path: crate::http::app_path(),
            ephemeral_connect_dir,
            ephemeral_files_dir,
            mounted_ids,
        })
    }

    pub fn mounted_ids(&self) -> &[String] {
        &self.mounted_ids
    }

    pub async fn shutdown(&self) {
        for plugin_id in self.mounted_ids.iter().rev() {
            let _ = self.kernel.unload(plugin_id).await;
        }
        if let Some(dir) = self.ephemeral_connect_dir.as_deref() {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(dir) = self.ephemeral_files_dir.as_deref() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

type MountedCore = (
    Arc<DynaConnectNativePlugin>,
    Option<PathBuf>,
    Option<PathBuf>,
    Arc<OwnerBridgePlugin>,
);

async fn mount_all_stages(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    legacy_pool_db: Option<&Path>,
    nacho_db: Option<&Path>,
    mounted_ids: &mut Vec<String>,
) -> Result<MountedCore, BootError> {
    mount_stage_1_compute_hosts(kernel, mounted_ids).await?;
    let model_pool = mount_stage_2_core(kernel, plugins, mounted_ids).await?;
    import_legacy_pool_file(kernel, &model_pool, legacy_pool_db).await;
    let ephemeral_files_dir = mount_stage_3_infra(kernel, plugins, nacho_db, mounted_ids).await?;
    let (connect, ephemeral_connect_dir) =
        mount_connect(kernel, &plugins.connect, nacho_db.is_none(), mounted_ids).await?;
    mount_stage_4_coordination(kernel, plugins, mounted_ids).await?;
    mount_stage_5_prompt_hooks(kernel, plugins, mounted_ids).await?;
    let owner = Arc::new(OwnerBridgePlugin::new());
    register(
        kernel,
        Arc::clone(&owner) as Arc<dyn PluginInstance>,
        Payload::empty(),
        mounted_ids,
    )
    .await?;
    Ok((connect, ephemeral_connect_dir, ephemeral_files_dir, owner))
}

async fn mount_stage_1_compute_hosts(
    kernel: &Kernel,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    register(
        kernel,
        Arc::new(HostsNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    Ok(())
}

async fn mount_stage_2_core(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    mounted: &mut Vec<String>,
) -> Result<Arc<DynaModelPoolPlugin>, BootError> {
    register(
        kernel,
        Arc::new(DynaAccountsPlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    let model_pool = Arc::new(build_model_pool(&plugins.model_pool)?);
    register(
        kernel,
        Arc::clone(&model_pool) as Arc<dyn PluginInstance>,
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaResponsibilitiesNativePlugin::new()),
        json_payload(&plugins.checkins)?,
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaLinkNativePlugin::new()),
        json_payload(&plugins.link)?,
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaProfilesNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    Ok(model_pool)
}

async fn mount_stage_3_infra(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    nacho_db: Option<&Path>,
    mounted: &mut Vec<String>,
) -> Result<Option<PathBuf>, BootError> {
    mount_runtimes(kernel, plugins, mounted).await?;
    let ephemeral_files_dir = mount_attachments_stack(kernel, nacho_db, mounted).await?;
    register(
        kernel,
        Arc::new(DynaOfficePreviewNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    let (agent_cli, agent_cli_payload) = build_agent_cli(plugins, nacho_db)?;
    register(kernel, agent_cli, agent_cli_payload, mounted).await?;
    register(
        kernel,
        Arc::new(DynaImagesNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaCiNativePlugin::new()),
        json_payload(&plugins.ci)?,
        mounted,
    )
    .await?;
    Ok(ephemeral_files_dir)
}

async fn mount_runtimes(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    register(
        kernel,
        Arc::new(RuntimePodmanNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    if let Some(podman_cfg) = plugins.runtime_podman.as_ref() {
        let payload = json_payload(podman_cfg)?;
        let _ = kernel
            .call_service(RUNTIME_PODMAN_SERVICE, "configure", payload)
            .await?;
    }
    register(
        kernel,
        Arc::new(RuntimeBoatNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(RuntimeIncusNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(SandboxRouterNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    Ok(())
}

async fn mount_attachments_stack(
    kernel: &Kernel,
    nacho_db: Option<&Path>,
    mounted: &mut Vec<String>,
) -> Result<Option<PathBuf>, BootError> {
    let staging_dir = nacho_host_local::default_file_staging_dir();
    let (root_dir, ephemeral) = match nacho_db {
        Some(path) => (
            path.parent().unwrap_or_else(|| Path::new(".")).join("files"),
            None,
        ),
        None => {
            let seq = EPHEMERAL_FILES_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "dynacho-files-mem-{}-{seq}",
                std::process::id()
            ));
            (dir.clone(), Some(dir))
        }
    };
    register(
        kernel,
        Arc::new(FileStoreLocalNativePlugin::new(root_dir, staging_dir)),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(MediaViewerNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    Ok(ephemeral)
}

async fn mount_connect(
    kernel: &Kernel,
    base: &ConnectConfig,
    in_memory: bool,
    mounted: &mut Vec<String>,
) -> Result<(Arc<DynaConnectNativePlugin>, Option<PathBuf>), BootError> {
    let mut cfg = base.clone();
    let mut ephemeral = None;
    if in_memory {
        cfg.no_tunnel = true;
        if cfg.data_dir.as_deref().is_none_or(|d| d.trim().is_empty()) {
            let seq = EPHEMERAL_CONNECT_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "dynacho-connect-mem-{}-{seq}",
                std::process::id()
            ));
            cfg.data_dir = Some(dir.to_string_lossy().into_owned());
            ephemeral = Some(dir);
        }
    }
    let connect = Arc::new(DynaConnectNativePlugin::new());
    register(
        kernel,
        Arc::clone(&connect) as Arc<dyn PluginInstance>,
        json_payload(&cfg)?,
        mounted,
    )
    .await?;
    Ok((connect, ephemeral))
}

fn build_agent_cli(
    plugins: &PluginsConfig,
    nacho_db: Option<&Path>,
) -> Result<(Arc<dyn PluginInstance>, Payload), BootError> {
    let cfg = &plugins.agent_cli;
    let data_dir = cfg
        .data_dir
        .clone()
        .or_else(|| nacho_db.and_then(Path::parent).map(|p| p.join("agent-cli")))
        .unwrap_or_else(|| std::env::temp_dir().join("dynacho-in-memory-agent-cli"));
    let agy_bin = cfg
        .agy_binary
        .clone()
        .unwrap_or_else(|| data_dir.join("cli").join("bin").join("agy"));
    let agy_hook = cfg
        .agy_hook_binary
        .clone()
        .unwrap_or_else(default_agy_hook_binary);
    let vibe_bin = cfg
        .vibe_binary
        .clone()
        .unwrap_or_else(|| data_dir.join("cli").join("bin").join("vibe-acp"));
    let claude_bin = cfg
        .claude_binary
        .clone()
        .unwrap_or_else(|| data_dir.join("cli").join("bin").join("claude"));
    let vendors: Vec<Arc<dyn AcpVendor>> = vec![
        Arc::new(AgyVendor::new(agy_bin, agy_hook)),
        Arc::new(VibeVendor::new(vibe_bin)),
        Arc::new(ClaudeVendor::new(claude_bin)),
    ];
    let plugin = Arc::new(DynaAgentCliNativePlugin::new(data_dir.clone(), vendors));
    let payload = json_payload(&json!({
        "data_dir": data_dir,
        "bind_addr": cfg.bind_addr,
    }))?;
    Ok((plugin, payload))
}

fn default_agy_hook_binary() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("dyna-agy-hook")))
        .filter(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dyna-agy-hook".to_owned())
}

async fn mount_stage_4_coordination(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    register(
        kernel,
        Arc::new(DynaRoomsNativePlugin::new()),
        json_payload(
            &plugins
                .rooms
                .to_mount_payload(plugins.context.owner_utc_offset_minutes),
        )?,
        mounted,
    )
    .await?;
    let defaults: [Arc<dyn PluginInstance>; 6] = [
        Arc::new(DynaJobsNativePlugin::new()),
        Arc::new(DynaOpsNativePlugin::new()),
        Arc::new(DynaGithubNativePlugin::new()),
        Arc::new(DynaSubscriptionsNativePlugin::new()),
        Arc::new(DynaWorkflowsNativePlugin::new()),
        Arc::new(DynaGoalsNativePlugin::new()),
    ];
    for plugin in defaults {
        register(kernel, plugin, Payload::empty(), mounted).await?;
    }
    Ok(())
}

async fn mount_stage_5_prompt_hooks(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    register(
        kernel,
        Arc::new(DynaAgentsMdNativePlugin::new()),
        json_payload(&plugins.agents_md)?,
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaContextNativePlugin::new()),
        json_payload(&plugins.context)?,
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaPromptDiffNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    Ok(())
}

async fn import_legacy_pool_file(
    kernel: &Kernel,
    model_pool: &DynaModelPoolPlugin,
    legacy_pool_db: Option<&Path>,
) {
    if let Some(path) = legacy_pool_db.filter(|path| path.exists())
        && let Err(err) = import_legacy_pool(kernel, model_pool, path).await
    {
        eprintln!("warning: {err}; the file was left in place");
    }
}

fn build_model_pool(config: &ModelPoolHostConfig) -> Result<DynaModelPoolPlugin, BootError> {
    let plugin = DynaModelPoolPlugin::new();
    let http = Arc::new(PoolHttpClient::default_client()?);
    let opencode_transport = Arc::clone(&http) as Arc<dyn HttpTransport>;
    let codex_transport: Arc<dyn CodexTransport> = http;
    let stream_ctx = plugin.context_cell().clone();
    let codex = Arc::new(CodexAdapter::new(codex_transport).with_stream_context(stream_ctx));
    let opencode_root = config
        .opencode_go_root
        .clone()
        .unwrap_or_else(|| OPENCODE_GO_DEFAULT_ROOT.to_owned());
    let opencode = Arc::new(
        OpenCodeGoAdapter::new(opencode_transport, opencode_root)
            .with_context(plugin.context_cell().clone()),
    );
    plugin.register_vendor(codex)?;
    plugin.register_vendor(opencode)?;
    Ok(plugin)
}

async fn register(
    kernel: &Kernel,
    instance: Arc<dyn PluginInstance>,
    config: Payload,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    let id = kernel.register_plugin(instance, config).await?;
    mounted.push(id);
    Ok(())
}

fn json_payload<T: Serialize>(value: &T) -> Result<Payload, BootError> {
    Ok(Payload::json(value)?)
}

fn ensure_parent_dir(path: &Path) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}
