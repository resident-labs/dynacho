use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_jobs::{
    BoxedStream, BoxedStreamOpen, BoxedStreamTransport, HostError as JobsHostError, HostFrame,
    HostFuture as JobsHostFuture, SandboxFrame,
};
use dyna_rooms::{
    ComputeCheckoutProbeState, ComputeExportError, ComputeExportTransfer, ComputeHydrateError,
    ComputeHydrateStatus, ComputeHydrateTransfer, ExportChangesFuture, ExportFuture,
    ExportWorkspaceChangesReq, ExportWorkspaceChangesRes, ExportWorkspaceFileReq,
    ExportWorkspaceFileRes, ExportedChangeEntry, HydrateComputeRepoReq, HydrateComputeRepoRes,
    HydrateFuture, MarkPublishedFuture, MarkWorkspacePublishedReq, MarkWorkspacePublishedRes,
    ProbeComputeRepoReq, ProbeComputeRepoRes, ProbeFuture, RemoveComputeRepoReq, RemoveFuture,
    WorkspaceIdentity,
    WorkspaceIdentityFuture, WorkspaceIdentityReq,
};
use nacho_kernel::{KernelError, PluginInstance};
use nacho_runtime_cloudflare::{
    CheckoutProbeState, ExportChangeEntry, ExportChangesReq, ExportFileReq, HydrateRepoReq,
    HydrateRepoStatus, MarkPublishedReq, ProbeRepoReq,
    RuntimeCloudflareNativePlugin, SandboxExecStream, SandboxStreamEvent, StreamExecOpenReq,
    StreamExecStart, StreamTerminal as CfStreamTerminal,
};
use serde_json::{Value, json};

use crate::github_archive::{TarballFetchReq, open_tarball_stream};

pub(crate) struct CloudflareBoxedTransport {
    plugin: Arc<RuntimeCloudflareNativePlugin>,
    services: Vec<String>,
}

impl CloudflareBoxedTransport {
    pub(crate) fn new(plugin: Arc<RuntimeCloudflareNativePlugin>) -> Self {
        let services = plugin.describe().provides;
        Self { plugin, services }
    }

    fn owns_service(&self, service: &str) -> bool {
        self.services.iter().any(|provided| provided == service)
    }
}

impl BoxedStreamTransport for CloudflareBoxedTransport {
    fn open_stream<'a>(
        &'a self,
        req: BoxedStreamOpen,
    ) -> JobsHostFuture<'a, Result<Box<dyn BoxedStream>, JobsHostError>> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(JobsHostError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support streaming execution",
                        req.service
                    ),
                ));
            }
            let expected_generation = req
                .generation
                .as_deref()
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .ok_or_else(|| {
                    JobsHostError::new(
                        "sandbox_generation_changed",
                        "sandbox generation is required to open exec stream",
                    )
                })?
                .to_owned();
            let timeout_ms = u64::try_from(req.ttl_ms).ok().filter(|&ms| ms > 0);
            let open_req = StreamExecOpenReq {
                session_id: req.session_id,
                run_id: req.run_id,
                start: StreamExecStart {
                    command: node_exec_command(&req.script),
                    cwd: req.cwd.unwrap_or_default(),
                    env: BTreeMap::new(),
                    timeout_ms,
                },
                expected_generation,
            };
            let stream = self
                .plugin
                .open_exec_stream(open_req)
                .await
                .map_err(kernel_to_jobs_err)?;
            Ok(Box::new(CloudflareBoxedStream {
                stream: Some(stream),
                terminal_emitted: false,
            }) as Box<dyn BoxedStream>)
        })
    }
}

struct CloudflareBoxedStream {
    stream: Option<SandboxExecStream>,
    terminal_emitted: bool,
}

impl BoxedStream for CloudflareBoxedStream {
    fn next_frame(&mut self) -> JobsHostFuture<'_, Result<Option<SandboxFrame>, JobsHostError>> {
        Box::pin(async move {
            let Some(stream) = self.stream.as_mut() else {
                return Ok(None);
            };
            if let Some(ev) = stream.next_event().await {
                return Ok(Some(map_stream_event(ev)));
            }
            if self.terminal_emitted {
                return Ok(None);
            }
            self.terminal_emitted = true;
            Ok(map_terminal(stream.terminal()))
        })
    }

    fn send_frame(&mut self, frame: HostFrame) -> JobsHostFuture<'_, Result<(), JobsHostError>> {
        Box::pin(async move {
            let Some(stream) = self.stream.as_ref() else {
                return Err(JobsHostError::new(
                    "sandbox_stream_closed",
                    "sandbox exec stream closed",
                ));
            };
            match frame {
                HostFrame::ToolRes {
                    id,
                    result,
                    error: Some(err),
                } => stream
                    .send_tool_error(
                        id,
                        json!({
                            "code": err.code,
                            "message": err.message,
                            "result": result,
                        }),
                    )
                    .await
                    .map_err(|e| JobsHostError::new(e.code, e.message)),
                HostFrame::ToolRes {
                    id,
                    result,
                    error: None,
                } => stream
                    .send_tool_result(id, result.unwrap_or(Value::Null))
                    .await
                    .map_err(|e| JobsHostError::new(e.code, e.message)),
                HostFrame::Cancel => stream
                    .cancel()
                    .await
                    .map_err(|e| JobsHostError::new(e.code, e.message)),
            }
        })
    }

    fn close(&mut self) -> JobsHostFuture<'_, ()> {
        Box::pin(async move {
            if let Some(stream) = self.stream.take() {
                stream.close();
            }
        })
    }
}

pub(crate) struct CloudflareComputeExport {
    plugin: Arc<RuntimeCloudflareNativePlugin>,
    services: Vec<String>,
}

impl CloudflareComputeExport {
    pub(crate) fn new(plugin: Arc<RuntimeCloudflareNativePlugin>) -> Self {
        let services = plugin.describe().provides;
        Self { plugin, services }
    }

    fn owns_service(&self, service: &str) -> bool {
        self.services.iter().any(|provided| provided == service)
    }

    async fn resolve_identity(
        &self,
        session_id: &str,
        expected_generation: Option<&str>,
        expected_workspace_id: Option<&str>,
    ) -> Result<(String, String), ComputeExportError> {
        let pinned_gen = expected_generation.map(str::trim).filter(|s| !s.is_empty());
        let pinned_ws = expected_workspace_id.map(str::trim).filter(|s| !s.is_empty());
        if let (Some(generation), Some(ws)) = (pinned_gen, pinned_ws) {
            return Ok((generation.to_owned(), ws.to_owned()));
        }
        let identity = self
            .plugin
            .session_identity(session_id)
            .await
            .map_err(kernel_to_export_err)?;
        let live_gen = identity
            .generation
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ComputeExportError::new(
                    "compute_unavailable",
                    "sandbox generation is unavailable",
                )
            })?;
        let live_ws = identity
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ComputeExportError::new(
                    "compute_unavailable",
                    "sandbox workspace identity is unavailable",
                )
            })?;
        if pinned_gen.is_some_and(|expected| expected != live_gen)
            || pinned_ws.is_some_and(|expected| expected != live_ws)
        {
            return Err(ComputeExportError::new(
                "sandbox_generation_changed",
                "sandbox identity did not match expected batch identity",
            ));
        }
        Ok((live_gen.to_owned(), live_ws.to_owned()))
    }
}

impl ComputeExportTransfer for CloudflareComputeExport {
    fn export_workspace_file<'a>(&'a self, req: ExportWorkspaceFileReq) -> ExportFuture<'a> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(ComputeExportError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support workspace file export",
                        req.service
                    ),
                ));
            }
            let (expected_generation, expected_workspace_id) = self
                .resolve_identity(
                    &req.session_id,
                    req.expected_generation.as_deref(),
                    req.expected_workspace_id.as_deref(),
                )
                .await?;
            let export_req = ExportFileReq {
                session_id: req.session_id,
                path: req.path,
                max_bytes: req.max_bytes,
                expected_generation,
                expected_workspace_id,
            };
            let res = self
                .plugin
                .export_workspace_file(&export_req)
                .await
                .map_err(kernel_to_export_err)?;
            Ok(ExportWorkspaceFileRes {
                bytes_base64: res.bytes_base64,
                size_bytes: res.size_bytes,
                generation: res.generation,
                workspace_id: res.workspace_id,
            })
        })
    }

    fn resolve_workspace_identity<'a>(
        &'a self,
        req: WorkspaceIdentityReq,
    ) -> WorkspaceIdentityFuture<'a> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(ComputeExportError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support workspace identity lookup",
                        req.service
                    ),
                ));
            }
            let (generation, workspace_id) = self
                .resolve_identity(&req.session_id, req.expected_generation.as_deref(), None)
                .await?;
            Ok(WorkspaceIdentity {
                generation,
                workspace_id,
            })
        })
    }

    fn export_workspace_changes<'a>(
        &'a self,
        req: ExportWorkspaceChangesReq,
    ) -> ExportChangesFuture<'a> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(ComputeExportError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support workspace changeset export",
                        req.service
                    ),
                ));
            }
            let cf_req = ExportChangesReq {
                session_id: req.session_id,
                repo_subpath: req.repo_subpath,
                base_tree_sha: req.base_tree_sha,
                base_commit_sha: req.base_commit_sha,
                expected_generation: req.expected_generation,
                expected_workspace_id: req.expected_workspace_id,
                max_entries: req.max_entries,
                max_file_bytes: req.max_file_bytes,
                max_total_bytes: req.max_total_bytes,
            };
            let res = self
                .plugin
                .export_workspace_changes(&cf_req)
                .await
                .map_err(kernel_to_export_err)?;
            let entries = res
                .entries
                .into_iter()
                .map(|entry| match entry {
                    ExportChangeEntry::File {
                        path,
                        mode,
                        bytes_base64,
                        size_bytes,
                    } => ExportedChangeEntry::File {
                        path,
                        mode,
                        bytes_base64,
                        size_bytes,
                    },
                    ExportChangeEntry::Delete { path } => ExportedChangeEntry::Delete { path },
                })
                .collect();
            Ok(ExportWorkspaceChangesRes {
                generation: res.generation,
                workspace_id: res.workspace_id,
                base_tree_sha: res.base_tree_sha,
                snapshot_tree_sha: res.snapshot_tree_sha,
                head_sha: res.head_sha,
                commit_subjects: res.commit_subjects,
                entries,
            })
        })
    }

    fn mark_workspace_published<'a>(
        &'a self,
        req: MarkWorkspacePublishedReq,
    ) -> MarkPublishedFuture<'a> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(ComputeExportError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support workspace publication checkpoints",
                        req.service
                    ),
                ));
            }
            let cf_req = MarkPublishedReq {
                session_id: req.session_id,
                repo_subpath: req.repo_subpath,
                branch: req.branch,
                snapshot_tree_sha: req.snapshot_tree_sha,
                expected_generation: req.expected_generation,
                expected_workspace_id: req.expected_workspace_id,
            };
            let res = self
                .plugin
                .mark_workspace_published(&cf_req)
                .await
                .map_err(kernel_to_export_err)?;
            Ok(MarkWorkspacePublishedRes {
                generation: res.generation,
                workspace_id: res.workspace_id,
                published_tree_sha: res.published_tree_sha,
            })
        })
    }
}

pub(crate) struct CloudflareComputeHydrate {
    plugin: Arc<RuntimeCloudflareNativePlugin>,
    services: Vec<String>,
}

impl CloudflareComputeHydrate {
    pub(crate) fn new(plugin: Arc<RuntimeCloudflareNativePlugin>) -> Self {
        let services = plugin.describe().provides;
        Self { plugin, services }
    }

    fn owns_service(&self, service: &str) -> bool {
        self.services.iter().any(|provided| provided == service)
    }
}

impl ComputeHydrateTransfer for CloudflareComputeHydrate {
    fn hydrate_repo<'a>(&'a self, req: HydrateComputeRepoReq) -> HydrateFuture<'a> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(ComputeHydrateError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support workspace repository hydration",
                        req.service
                    ),
                ));
            }
            let fetch_req = TarballFetchReq {
                api_base: &req.github_api_base,
                owner: &req.owner,
                repo: &req.repo,
                commit_sha: &req.base_commit,
                auth_scheme: &req.github_auth_scheme,
                token: &req.github_token,
            };
            let stream = open_tarball_stream(&fetch_req).await?;
            let exceeded_cap = stream.exceeded_cap_flag();
            let cf_req = HydrateRepoReq {
                session_id: req.session_id,
                repo_subpath: req.repo_subpath,
                branch: req.branch,
                base_commit: req.base_commit,
                expected_tree_sha: req.expected_tree_sha,
                expected_generation: req.expected_generation,
                expected_workspace_id: req.expected_workspace_id,
                git_user_name: req.git_user_name,
                git_user_email: req.git_user_email,
            };
            let res = self
                .plugin
                .hydrate_workspace_repo(&cf_req, stream)
                .await
                .map_err(|err| {
                    if exceeded_cap.load(Ordering::Relaxed) {
                        ComputeHydrateError::new(
                            "payload_too_large",
                            "GitHub archive exceeds 32 MiB limit",
                        )
                    } else {
                        kernel_to_hydrate_err(err)
                    }
                })?;
            Ok(HydrateComputeRepoRes {
                status: match res.status {
                    HydrateRepoStatus::Hydrated => ComputeHydrateStatus::Hydrated,
                    HydrateRepoStatus::AlreadyPresent => ComputeHydrateStatus::AlreadyPresent,
                },
                generation: res.generation,
                workspace_id: res.workspace_id,
                repo_subpath: res.repo_subpath,
                branch: res.branch,
                head_sha: res.head_sha,
                tree_sha: res.tree_sha,
            })
        })
    }

    fn remove_repo<'a>(&'a self, req: RemoveComputeRepoReq) -> RemoveFuture<'a> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(ComputeHydrateError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support workspace repository removal",
                        req.service
                    ),
                ));
            }
            if !is_plain_repo_subpath(&req.repo_subpath) {
                return Err(ComputeHydrateError::new(
                    "invalid_repo_subpath",
                    "repo_subpath must be a relative owner/name path",
                ));
            }
            let open_req = StreamExecOpenReq {
                session_id: req.session_id,
                run_id: format!("remove-repo-{}", req.expected_workspace_id),
                start: StreamExecStart {
                    command: format!("rm -rf -- '{}'", req.repo_subpath),
                    cwd: String::new(),
                    env: BTreeMap::new(),
                    timeout_ms: Some(60_000),
                },
                expected_generation: req.expected_generation,
            };
            let mut stream = self
                .plugin
                .open_exec_stream(open_req)
                .await
                .map_err(kernel_to_hydrate_err)?;
            while stream.next_event().await.is_some() {}
            let terminal = stream.terminal();
            stream.close();
            match terminal {
                Some(CfStreamTerminal::Exit { code: 0, .. }) => Ok(()),
                _ => Err(ComputeHydrateError::new(
                    "remove_failed",
                    "removing the repository checkout did not exit cleanly",
                )),
            }
        })
    }

    fn probe_repo<'a>(&'a self, req: ProbeComputeRepoReq) -> ProbeFuture<'a> {
        Box::pin(async move {
            if !self.owns_service(&req.service) {
                return Err(ComputeHydrateError::new(
                    "unsupported_provider",
                    format!(
                        "compute service '{}' does not support workspace repository probing",
                        req.service
                    ),
                ));
            }
            let cf_req = ProbeRepoReq {
                session_id: req.session_id,
                repo_subpath: req.repo_subpath,
                expected_base_tree_sha: req.expected_base_tree_sha,
                expected_generation: req.expected_generation,
                expected_workspace_id: req.expected_workspace_id,
            };
            let res = self
                .plugin
                .probe_workspace_repo(&cf_req)
                .await
                .map_err(kernel_to_hydrate_err)?;
            let state = match res.state {
                CheckoutProbeState::Absent => ComputeCheckoutProbeState::Absent,
                CheckoutProbeState::PlainCheckout {
                    head_sha,
                    has_expected_tree,
                } => ComputeCheckoutProbeState::PlainCheckout {
                    head_sha,
                    has_expected_tree,
                },
                CheckoutProbeState::Unsupported { reason } => {
                    ComputeCheckoutProbeState::Unsupported { reason }
                }
            };
            Ok(ProbeComputeRepoRes {
                generation: res.generation,
                workspace_id: res.workspace_id,
                state,
            })
        })
    }
}

fn is_plain_repo_subpath(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != ".." && seg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
}

fn node_exec_command(script: &str) -> String {
    let encoded = STANDARD.encode(script);
    format!(
        "command -v node >/dev/null || {{ echo 'Sandbox JavaScript requires Node.js'; exit 127; }}; d=$(mktemp -d); printf %s {encoded} | base64 -d >\"$d/code.cjs\"; node \"$d/code.cjs\"; rc=$?; rm -rf \"$d\"; exit $rc"
    )
}

fn map_stream_event(ev: SandboxStreamEvent) -> SandboxFrame {
    match ev {
        SandboxStreamEvent::Stdout { chunk } => SandboxFrame::Stdout { chunk },
        SandboxStreamEvent::Stderr { chunk } => SandboxFrame::Stderr { chunk },
        SandboxStreamEvent::ToolReq { id, method, params } => {
            SandboxFrame::ToolReq { id, method, params }
        }
        SandboxStreamEvent::Exit {
            code,
            output_truncated,
        } => SandboxFrame::Exit {
            code,
            output_truncated,
        },
    }
}

fn map_terminal(terminal: Option<CfStreamTerminal>) -> Option<SandboxFrame> {
    match terminal {
        Some(CfStreamTerminal::Cancelled) => Some(SandboxFrame::Cancelled),
        Some(CfStreamTerminal::Failed(err)) => Some(SandboxFrame::Failed {
            message: err.message,
        }),
        Some(CfStreamTerminal::Exit { .. } | CfStreamTerminal::Disconnected(_)) | None => None,
    }
}

fn kernel_to_jobs_err(error: KernelError) -> JobsHostError {
    match error {
        KernelError::Plugin { code, message } => JobsHostError::new(code, message),
        other => JobsHostError::new("kernel", other.to_string()),
    }
}

fn kernel_to_export_err(error: KernelError) -> ComputeExportError {
    match error {
        KernelError::Plugin { code, message } => ComputeExportError::new(code, message),
        other => ComputeExportError::new("kernel", other.to_string()),
    }
}

fn kernel_to_hydrate_err(error: KernelError) -> ComputeHydrateError {
    match error {
        KernelError::Plugin { code, message } => ComputeHydrateError::new(code, message),
        other => ComputeHydrateError::new("kernel", other.to_string()),
    }
}
