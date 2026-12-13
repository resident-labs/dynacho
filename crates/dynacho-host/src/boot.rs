use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_cli_host::AgentCliHost;
use dyna_accounts::DynaAccountsPlugin;
use dyna_acp_providers::{DynaAgentCliNativePlugin, VendorBinaryOverrides, default_vendors};
use dyna_agents_md::DynaAgentsMdNativePlugin;
use dyna_connect::{ConnectConfig, DynaConnectNativePlugin};
use dyna_context::DynaContextNativePlugin;
use dyna_goals::DynaGoalsNativePlugin;
use dyna_jobs::DynaJobsNativePlugin;
use dyna_machine_tools::DynaMachineToolsNativePlugin;
use dyna_machines::DynaMachinesNativePlugin;
use dyna_marketplace::DynaMarketplacePlugin;
use dyna_model_usage::ModelUsageNativePlugin;
use dyna_provider_pool::DynaProviderPoolPlugin;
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
use dyna_skills::DynaSkillsNativePlugin;
use dyna_subscriptions::DynaSubscriptionsNativePlugin;
use dyna_workflows::DynaWorkflowsNativePlugin;
use nacho_contracts::runtime::SetDefaultRuntimeReq;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_kernel::{Kernel, KernelError, Payload, PluginInstance};
use nacho_media_viewer::MediaViewerNativePlugin;
use nacho_runtime_cloudflare::RuntimeCloudflareNativePlugin;
use nacho_runtime_registry::RuntimeRegistryNativePlugin;
use rpc_acp::RpcAcpPlugin;
use serde::Serialize;
use serde_json::json;
use thiserror::Error;

use crate::attachment_delivery::{AttachmentCompute, CloudflareAttachmentTransfer, NativeRoute};
use crate::compute_adapters::{
    CloudflareBoxedTransport, CloudflareComputeExport, CloudflareComputeHydrate,
};
use crate::config::{ModelPoolHostConfig, PluginsConfig, ResolvedConfig};
use crate::owner_bridge::OwnerBridgePlugin;
use crate::wasm_plugins::{load_wasm_dir, report_missing, settle_wasm_sources};

const LOCAL_RUNTIME_PLUGIN_ID: &str = "nacho.runtime.local";
const RUNTIME_REGISTRY_PLUGIN_ID: &str = "nacho.runtime.registry";

const REPLACED_NACHO_PLUGINS: [&str; 19] = [
    "nacho.orchestration",
    "nacho.swarm",
    "nacho.ui.sidebar",
    "nacho.ui.conversation",
    "nacho.ui.workbench",
    "nacho.plugin-devtools",
    "nacho.provider.anthropic",
    "nacho.provider.deepseek",
    "nacho.provider.openai",
    "nacho.provider.openrouter",
    "nacho.provider.gemini",
    "nacho.provider.ollama",
    "nacho.provider.alibaba-token-plan",
    "nacho.provider.opencode-go",
    "nacho.providers",
    "nacho.plugin-repos",
    "nacho.host.browser-auth",
    "nacho.compute.local",
    "nacho.runtime.cloudflare",
];
const HIDDEN_NACHO_TOOL_PLUGINS: [&str; 1] = ["nacho.github"];
const RETIRED_DYNA_TOOL_PLUGINS: [&str; 1] = ["dyna.github"];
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
    sandbox_mcp_shutdown: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    mounted_ids: Vec<String>,
}

struct BootOpts<'a> {
    nacho_db: Option<&'a Path>,
    wasm_dir: Option<&'a Path>,
    safe_mode: bool,
    plugins: &'a PluginsConfig,
}

impl DynachoHost {
    pub async fn boot(config: &ResolvedConfig) -> Result<Self, BootError> {
        ensure_parent_dir(&config.nacho_db_path)?;
        Self::boot_internal(BootOpts {
            nacho_db: Some(config.nacho_db_path.as_path()),
            wasm_dir: Some(config.plugins_dir.as_path()),
            safe_mode: config.safe_mode,
            plugins: &config.plugins,
        })
        .await
    }

    pub async fn boot_in_memory(
        plugins: &PluginsConfig,
        safe_mode: bool,
    ) -> Result<Self, BootError> {
        Self::boot_internal(BootOpts {
            nacho_db: None,
            wasm_dir: None,
            safe_mode,
            plugins,
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn boot_in_memory_with_plugins_dir(
        plugins: &PluginsConfig,
        plugins_dir: &Path,
    ) -> Result<Self, BootError> {
        Self::boot_internal(BootOpts {
            nacho_db: None,
            wasm_dir: Some(plugins_dir),
            safe_mode: false,
            plugins,
        })
        .await
    }

    async fn boot_internal(opts: BootOpts<'_>) -> Result<Self, BootError> {
        let BootOpts {
            nacho_db,
            wasm_dir,
            safe_mode,
            plugins,
        } = opts;
        let (kernel, rpc) =
            nacho_host_local::boot_full_kernel_with_options(nacho_db, safe_mode).await?;
        for plugin_id in REPLACED_NACHO_PLUGINS {
            kernel.unload(plugin_id).await?;
        }
        for plugin_id in HIDDEN_NACHO_TOOL_PLUGINS {
            kernel
                .call_service(
                    "service.tools",
                    "hide_plugin_tools",
                    Payload::json(&json!({ "plugin_id": plugin_id }))?,
                )
                .await?;
        }
        for plugin_id in RETIRED_DYNA_TOOL_PLUGINS {
            kernel
                .call_service(
                    "service.tools",
                    "unregister_plugin",
                    Payload::json(&json!({ "plugin_id": plugin_id }))?,
                )
                .await?;
        }
        let mut mounted_ids = Vec::new();
        if let (Some(dir), false) = (wasm_dir, safe_mode) {
            let loaded = load_wasm_dir(&kernel, dir).await;
            mounted_ids.extend(settle_wasm_sources(&kernel, loaded).await);
        }
        let core = mount_all_stages(&kernel, &opts, &mut mounted_ids).await?;
        if let (Some(dir), false) = (wasm_dir, safe_mode) {
            report_missing(&kernel, dir);
        }
        Ok(Self {
            kernel,
            rpc,
            owner: core.owner,
            connect: core.connect,
            connect_port: (plugins.connect.app_port > 0).then_some(plugins.connect.app_port),
            app_path: crate::http::app_path(),
            ephemeral_connect_dir: core.ephemeral_connect_dir,
            ephemeral_files_dir: core.ephemeral_files_dir,
            sandbox_mcp_shutdown: std::sync::Mutex::new(core.sandbox_mcp_shutdown),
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
        let _ = self
            .sandbox_mcp_shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(dir) = self.ephemeral_connect_dir.as_deref() {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(dir) = self.ephemeral_files_dir.as_deref() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

struct MountedCore {
    connect: Arc<DynaConnectNativePlugin>,
    ephemeral_connect_dir: Option<PathBuf>,
    ephemeral_files_dir: Option<PathBuf>,
    owner: Arc<OwnerBridgePlugin>,
    sandbox_mcp_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

struct Stage3Infra {
    ephemeral_files_dir: Option<PathBuf>,
    compute: RoomsCompute,
    sandbox_mcp_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

struct RoomsCompute {
    cf: Arc<RuntimeCloudflareNativePlugin>,
    rooms: Arc<DynaRoomsNativePlugin>,
    route: Option<NativeRoute>,
}

impl RoomsCompute {
    fn new(delivery: bool) -> Self {
        let cf = Arc::new(RuntimeCloudflareNativePlugin::new());
        let mut rooms = DynaRoomsNativePlugin::new()
            .with_compute_export(Arc::new(CloudflareComputeExport::new(cf.clone())))
            .with_compute_hydrate(Arc::new(CloudflareComputeHydrate::new(cf.clone())))
            .with_github_tool_defs(nacho_github::tool_defs());
        let route = if delivery {
            NativeRoute::from_manifest(cf.describe())
        } else {
            None
        };
        if route.is_some() {
            rooms = rooms
                .with_attachment_transfer(Arc::new(CloudflareAttachmentTransfer(cf.clone())));
        }
        Self {
            cf,
            rooms: Arc::new(rooms),
            route,
        }
    }

    fn provider(&self) -> Arc<dyn PluginInstance> {
        if let Some(route) = &self.route {
            Arc::new(AttachmentCompute::new(
                self.cf.clone(),
                Arc::downgrade(&self.rooms),
                route.clone(),
            ))
        } else {
            self.cf.clone()
        }
    }
}

struct AgentCliMount {
    plugin: Arc<DynaAgentCliNativePlugin>,
    payload: Payload,
    sandbox_mcp_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

async fn mount_all_stages(
    kernel: &Kernel,
    opts: &BootOpts<'_>,
    mounted_ids: &mut Vec<String>,
) -> Result<MountedCore, BootError> {
    let plugins = opts.plugins;
    mount_stage_2_core(kernel, plugins, mounted_ids).await?;
    let stage3 = mount_stage_3_infra(kernel, opts, mounted_ids).await?;
    let (connect, ephemeral_connect_dir) = mount_connect(
        kernel,
        &plugins.connect,
        opts.nacho_db.is_none(),
        mounted_ids,
    )
    .await?;
    mount_stage_4_coordination(kernel, plugins, stage3.compute, mounted_ids).await?;
    mount_stage_5_prompt_hooks(kernel, plugins, mounted_ids).await?;
    let owner = Arc::new(OwnerBridgePlugin::new());
    register(
        kernel,
        Arc::clone(&owner) as Arc<dyn PluginInstance>,
        Payload::empty(),
        mounted_ids,
    )
    .await?;
    Ok(MountedCore {
        connect,
        ephemeral_connect_dir,
        ephemeral_files_dir: stage3.ephemeral_files_dir,
        owner,
        sandbox_mcp_shutdown: stage3.sandbox_mcp_shutdown,
    })
}

async fn mount_stage_2_core(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    register(
        kernel,
        Arc::new(DynaAccountsPlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaProviderPoolPlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(ModelUsageNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(build_model_pool(&plugins.model_pool)?),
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
        Arc::new(DynaProfilesNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    Ok(())
}

async fn mount_stage_3_infra(
    kernel: &Kernel,
    opts: &BootOpts<'_>,
    mounted: &mut Vec<String>,
) -> Result<Stage3Infra, BootError> {
    let compute = RoomsCompute::new(opts.plugins.rooms.deliver_workspace_attachments);
    mount_runtimes(kernel, compute.provider(), mounted).await?;
    let ephemeral_files_dir =
        mount_attachments_stack(kernel, opts.nacho_db, &compute, mounted).await?;
    register(
        kernel,
        Arc::new(DynaOfficePreviewNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    let agent_cli = build_agent_cli(opts, compute.route.is_some()).await?;
    register(
        kernel,
        Arc::clone(&agent_cli.plugin) as Arc<dyn PluginInstance>,
        agent_cli.payload,
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaMarketplacePlugin::default()),
        Payload::empty(),
        mounted,
    )
    .await?;
    register(
        kernel,
        Arc::new(DynaMachinesNativePlugin::new()),
        Payload::empty(),
        mounted,
    )
    .await?;
    Ok(Stage3Infra {
        ephemeral_files_dir,
        compute,
        sandbox_mcp_shutdown: agent_cli.sandbox_mcp_shutdown,
    })
}

async fn mount_runtimes(
    kernel: &Kernel,
    provider: Arc<dyn PluginInstance>,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    let local_id = LOCAL_RUNTIME_PLUGIN_ID
        .rsplit('.')
        .next()
        .unwrap_or_default();
    install_local_only_runtime_registry(kernel, local_id).await?;
    register(kernel, provider, Payload::empty(), mounted).await?;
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
    migrate_runtime_storage_to_local(kernel, local_id).await?;
    Ok(())
}

async fn install_local_only_runtime_registry(
    kernel: &Kernel,
    local_id: &str,
) -> Result<(), BootError> {
    let registry = RuntimeRegistryNativePlugin::new().with_allowed_runtime_ids([local_id]);
    kernel
        .reload_plugin(
            RUNTIME_REGISTRY_PLUGIN_ID,
            Arc::new(registry) as Arc<dyn PluginInstance>,
            None,
        )
        .await?;
    Ok(())
}

async fn migrate_runtime_storage_to_local(
    kernel: &Kernel,
    local_id: &str,
) -> Result<(), BootError> {
    let default_entry: KvGetRes = kernel
        .call_service(
            "service.storage",
            "kv_get",
            json_payload(&KvGetReq {
                namespace: "runtimes".to_owned(),
                key: "default".to_owned(),
            })?,
        )
        .await?
        .parse_json()?;
    if default_entry
        .value
        .as_ref()
        .and_then(|v| v.as_str())
        .is_some_and(|id| id != local_id)
    {
        kernel
            .call_service(
                "service.runtimes",
                "set_default",
                json_payload(&SetDefaultRuntimeReq {
                    runtime_id: local_id.to_owned(),
                })?,
            )
            .await?;
    }
    let threads: KvListRes = kernel
        .call_service(
            "service.storage",
            "kv_list",
            json_payload(&KvListReq {
                namespace: "runtime_threads".to_owned(),
                prefix: String::new(),
            })?,
        )
        .await?
        .parse_json()?;
    for entry in threads.entries {
        if entry.value.as_str() != Some(local_id) {
            kernel
                .call_service(
                    "service.storage",
                    "kv_put",
                    json_payload(&KvPutReq {
                        namespace: "runtime_threads".to_owned(),
                        key: entry.key,
                        value: serde_json::Value::String(local_id.to_owned()),
                    })?,
                )
                .await?;
        }
    }
    migrate_rooms_runtime_storage_to_local(kernel, local_id).await
}

async fn migrate_rooms_runtime_storage_to_local(
    kernel: &Kernel,
    local_id: &str,
) -> Result<(), BootError> {
    let metas: KvListRes = kernel
        .call_service(
            "service.storage",
            "kv_list",
            json_payload(&KvListReq {
                namespace: "dyna_rooms_meta".to_owned(),
                prefix: String::new(),
            })?,
        )
        .await?
        .parse_json()?;
    for mut entry in metas.entries {
        if let Some(obj) = entry.value.as_object_mut()
            && obj
                .get("runtime")
                .and_then(|v| v.as_str())
                .is_some_and(|rt| rt != local_id)
        {
            obj.remove("runtime");
            kernel
                .call_service(
                    "service.storage",
                    "kv_put",
                    json_payload(&KvPutReq {
                        namespace: "dyna_rooms_meta".to_owned(),
                        key: entry.key,
                        value: entry.value,
                    })?,
                )
                .await?;
        }
    }
    migrate_room_trees_runtime_to_local(kernel, local_id).await
}

async fn migrate_room_trees_runtime_to_local(
    kernel: &Kernel,
    local_id: &str,
) -> Result<(), BootError> {
    let trees: KvListRes = kernel
        .call_service(
            "service.storage",
            "kv_list",
            json_payload(&KvListReq {
                namespace: "dyna_rooms_tree".to_owned(),
                prefix: String::new(),
            })?,
        )
        .await?
        .parse_json()?;
    for mut entry in trees.entries {
        let mut changed = false;
        if let Some(sessions) = entry
            .value
            .get_mut("sessions")
            .and_then(|s| s.as_object_mut())
        {
            for session in sessions.values_mut() {
                if let Some(obj) = session.as_object_mut()
                    && obj
                        .get("runtime")
                        .and_then(|v| v.as_str())
                        .is_some_and(|rt| rt != local_id)
                {
                    obj.insert(
                        "runtime".to_owned(),
                        serde_json::Value::String(local_id.to_owned()),
                    );
                    changed = true;
                }
            }
        }
        if changed {
            kernel
                .call_service(
                    "service.storage",
                    "kv_put",
                    json_payload(&KvPutReq {
                        namespace: "dyna_rooms_tree".to_owned(),
                        key: entry.key,
                        value: entry.value,
                    })?,
                )
                .await?;
        }
    }
    Ok(())
}

async fn mount_attachments_stack(
    kernel: &Kernel,
    nacho_db: Option<&Path>,
    compute: &RoomsCompute,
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
        Arc::new(crate::file_store::DynachoFileStore::new(
            root_dir,
            staging_dir,
            compute
                .route
                .clone()
                .map(|route| (route, Arc::downgrade(&compute.rooms))),
        )),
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

async fn bind_sandbox_mcp_listener(
    bind_addr: &str,
) -> Result<(tokio::net::TcpListener, std::net::SocketAddr), String> {
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|err| err.to_string())?;
    let addr = listener.local_addr().map_err(|err| err.to_string())?;
    if !addr.ip().is_loopback() {
        return Err("ACP sandbox MCP must listen on loopback".to_owned());
    }
    Ok((listener, addr))
}

async fn build_agent_cli(
    opts: &BootOpts<'_>,
    defer_attachment_paths: bool,
) -> Result<AgentCliMount, BootError> {
    let cfg = &opts.plugins.agent_cli;
    let data_dir = cfg
        .data_dir
        .clone()
        .or_else(|| {
            opts.nacho_db
                .and_then(Path::parent)
                .map(|p| p.join("agent-cli"))
        })
        .unwrap_or_else(|| std::env::temp_dir().join("dynacho-in-memory-agent-cli"));
    let overrides = VendorBinaryOverrides {
        agy_binary: cfg.agy_binary.clone(),
        agy_hook_binary: cfg.agy_hook_binary.clone(),
        vibe_binary: cfg.vibe_binary.clone(),
        claude_binary: cfg.claude_binary.clone(),
    };
    let vendors = default_vendors(&data_dir, &overrides);
    let process_runtime = Arc::new(AgentCliHost::new());
    let bind_addr = cfg
        .bind_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1:0");
    let bound = bind_sandbox_mcp_listener(bind_addr).await;
    let binding = bound.as_ref().map(|(_, addr)| *addr).map_err(Clone::clone);
    let plugin = Arc::new(
        DynaAgentCliNativePlugin::new(data_dir.clone(), vendors, process_runtime, binding)
            .with_required_rooms_admission()
            .with_deferred_attachment_paths(defer_attachment_paths),
    );
    let sandbox_mcp_shutdown = match bound {
        Ok((listener, _)) => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let router = Arc::clone(&plugin).sandbox_mcp_router();
            tokio::spawn(async move {
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            });
            Some(tx)
        }
        Err(_) => None,
    };
    let payload = json_payload(&json!({
        "data_dir": data_dir,
    }))?;
    Ok(AgentCliMount {
        plugin,
        payload,
        sandbox_mcp_shutdown,
    })
}

async fn mount_stage_4_coordination(
    kernel: &Kernel,
    plugins: &PluginsConfig,
    compute: RoomsCompute,
    mounted: &mut Vec<String>,
) -> Result<(), BootError> {
    register(
        kernel,
        compute.rooms,
        json_payload(
            &plugins
                .rooms
                .to_mount_payload(plugins.context.owner_utc_offset_minutes),
        )?,
        mounted,
    )
    .await?;
    let boxed_transport = Arc::new(CloudflareBoxedTransport::new(compute.cf));
    for plugin in [
        Arc::new(DynaJobsNativePlugin::with_boxed_transport(boxed_transport))
            as Arc<dyn PluginInstance>,
        Arc::new(DynaOpsNativePlugin::new()),
        Arc::new(DynaMachineToolsNativePlugin::new()),
        Arc::new(DynaSubscriptionsNativePlugin::new()),
        Arc::new(DynaWorkflowsNativePlugin::new()),
        Arc::new(DynaGoalsNativePlugin::new()),
    ] {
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
        Arc::new(DynaSkillsNativePlugin::default()),
        Payload::empty(),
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
