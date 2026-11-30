use dyna_images_core::{
    BuildLease, HostBuildRecord, ImageMeta, def_key, image_tag, lease_ttl_secs, normalize_scope,
    resolve_base_tag,
};
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError};
use crate::podman::{self, PodmanBuildReq};
use crate::store;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct BuildReq {
    pub name: String,
    #[serde(default)]
    pub scope: Option<String>,
    pub host_id: String,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BuildRes {
    pub image_ref: String,
    pub built: bool,
}

struct BuildPlan {
    scope: String,
    meta: ImageMeta,
    wanted_tag: String,
    resolved_base: String,
}

pub(crate) async fn build_on_host<H: Host + ?Sized>(
    host: &H,
    req: BuildReq,
) -> Result<BuildRes, HostError> {
    let plan = prepare_build_plan(host, &req).await?;
    let now = host.now_secs();
    let ttl = lease_ttl_secs(req.timeout_ms);
    let holder_id = format!("{}:{}:{}:{}", req.host_id, plan.scope, plan.meta.name, now);
    let lease = BuildLease {
        host_id: req.host_id.clone(),
        holder_id: holder_id.clone(),
        scope: plan.scope.clone(),
        name: plan.meta.name.clone(),
        tag: plan.wanted_tag.clone(),
        acquired_at_secs: now,
        expires_at_secs: now.saturating_add(ttl),
    };
    if !store::acquire_host_lease(host, &lease).await? {
        return Err(HostError::new(
            "host_busy",
            format!("host '{}' already has an active build lease", req.host_id),
        ));
    }
    let result = run_leased_build(host, &req, &plan).await;
    let _ = store::release_host_lease(host, &req.host_id, &holder_id).await;
    result
}

async fn prepare_build_plan<H: Host + ?Sized>(
    host: &H,
    req: &BuildReq,
) -> Result<BuildPlan, HostError> {
    let scope = normalize_scope(req.scope.as_deref());
    let (defs, _) = store::load_defs(host).await?;
    let Some(meta) = defs.get(&def_key(&scope, &req.name)).cloned() else {
        return Err(HostError::new(
            "not_found",
            format!("image '{}:{}' is not defined", scope, req.name),
        ));
    };
    let resolved_base = resolve_base_tag(&defs, &scope, meta.base.as_ref())
        .map_err(|err| HostError::new("invalid_image", err.to_string()))?;
    let wanted_tag = image_tag(&meta.name, &resolved_base, &meta.tree_id);
    Ok(BuildPlan {
        scope,
        meta,
        wanted_tag,
        resolved_base,
    })
}

async fn run_leased_build<H: Host + ?Sized>(
    host: &H,
    req: &BuildReq,
    plan: &BuildPlan,
) -> Result<BuildRes, HostError> {
    if podman::image_exists(host, &req.host_id, &plan.wanted_tag).await? {
        record_outcome(host, &req.host_id, plan, None).await?;
        return Ok(BuildRes {
            image_ref: plan.wanted_tag.clone(),
            built: false,
        });
    }
    let Some(bundle) = store::load_files(host, &plan.scope, &plan.meta.name).await? else {
        return Err(HostError::new(
            "not_found",
            format!("files for image '{}:{}' missing", plan.scope, plan.meta.name),
        ));
    };
    let build_arg = plan
        .meta
        .base
        .as_ref()
        .map(|b| (b.build_arg.as_str(), plan.resolved_base.as_str()));
    let podman_req = PodmanBuildReq {
        host_id: &req.host_id,
        tag: &plan.wanted_tag,
        files: &bundle.files,
        build_arg,
        timeout_ms: req.timeout_ms,
    };
    match podman::build_image(host, podman_req).await {
        Ok(()) => {
            let prune_prefix = format!("{}:", plan.meta.name);
            let _ = podman::prune_images(
                host,
                &req.host_id,
                &prune_prefix,
                std::slice::from_ref(&plan.wanted_tag),
            )
            .await;
            record_outcome(host, &req.host_id, plan, None).await?;
            Ok(BuildRes {
                image_ref: plan.wanted_tag.clone(),
                built: true,
            })
        }
        Err(err) => {
            let _ = record_outcome(host, &req.host_id, plan, Some(err.message.clone())).await;
            Err(err)
        }
    }
}

async fn record_outcome<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
    plan: &BuildPlan,
    last_error: Option<String>,
) -> Result<(), HostError> {
    store::record_build(
        host,
        HostBuildRecord {
            host_id: host_id.to_owned(),
            scope: plan.scope.clone(),
            name: plan.meta.name.clone(),
            tag: plan.wanted_tag.clone(),
            built_at_secs: host.now_secs(),
            last_error,
        },
    )
    .await
}
