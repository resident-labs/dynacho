use std::collections::BTreeMap;

use dyna_caller::CallerPolicy;
use dyna_images_core::{
    BaseImageRef, BuildLease, EnsureState, FileEntry, HostBuildStatus, ImageFiles, ImageMeta,
    ImageSummary, check_scope_limits, compute_ensure_state, def_key, host_build_key, image_tag,
    normalize_scope, resolve_base_tag, resolve_image_tag, tree_id, validate_files, validate_name,
    validate_scope,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::build::{self, BuildReq};
use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{KEY_BUILDS, KEY_DEFS, SERVICE, files_key};
use crate::podman;
use crate::reconcile;
use crate::store::{self, MAX_CAS_ATTEMPTS, PendingTarget};

#[derive(Debug, Deserialize)]
struct DefineReq {
    name: String,
    #[serde(default)]
    scope: Option<String>,
    files: BTreeMap<String, FileEntry>,
    #[serde(default)]
    base: Option<BaseImageRef>,
}

#[derive(Debug, Serialize)]
struct DefineRes {
    name: String,
    scope: String,
    tree_id: String,
    tag: String,
}

#[derive(Debug, Deserialize)]
struct RemoveReq {
    name: String,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Serialize)]
struct RemoveRes {
    removed: bool,
}

#[derive(Debug, Deserialize)]
struct GetReq {
    name: String,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Serialize)]
struct GetRes {
    #[serde(skip_serializing_if = "Option::is_none")]
    definition: Option<ImageMeta>,
}

#[derive(Debug, Default, Deserialize)]
struct ListReq {
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Serialize)]
struct ListRes {
    images: Vec<ImageSummary>,
}

#[derive(Debug, Deserialize)]
struct EnsureReq {
    name: String,
    #[serde(default)]
    scope: Option<String>,
    host_id: String,
    #[serde(default)]
    verify_on_host: bool,
}

#[derive(Debug, Serialize)]
struct EnsureRes {
    ready: bool,
    state: EnsureState,
    image_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StatusReq {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    host_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusRes {
    builds: Vec<HostBuildStatus>,
    active_leases: Vec<BuildLease>,
}

#[derive(Debug, Deserialize)]
struct PruneHostReq {
    host_id: String,
    name_prefix: String,
    #[serde(default)]
    keep_tags: Vec<String>,
}

#[derive(Debug, Serialize)]
struct PruneHostRes {
    removed: Vec<String>,
}

pub(crate) fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_methods(
            &["define", "remove", "build", "prune_host"],
            &["dyna.ci", "dyna.rooms", "dyna.runtime-podman", "dyna.owner"],
        )
        .allow_any("get")
        .allow_any("list")
        .allow_any("ensure")
        .allow_any("status")
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    match method {
        "define" => encode(&define(host, decode(input)?).await?),
        "remove" => encode(&remove(host, decode(input)?).await?),
        "get" => encode(&get(host, decode(input)?).await?),
        "list" => encode(&list(host, decode_or_default(input)?).await?),
        "ensure" => encode(&ensure(host, decode(input)?).await?),
        "build" => {
            let req: BuildReq = decode(input)?;
            encode(&build::build_on_host(host, req).await?)
        }
        "status" => encode(&status(host, decode_or_default(input)?).await?),
        "prune_host" => encode(&prune_host(host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {service}.{method}"),
        )),
    }
}

fn decode_or_default<T: Default + serde::de::DeserializeOwned>(
    input: Value,
) -> Result<T, HostError> {
    if input.is_null() {
        Ok(T::default())
    } else {
        decode(input)
    }
}

async fn define<H: Host + ?Sized>(host: &H, req: DefineReq) -> Result<DefineRes, HostError> {
    let scope = normalize_scope(req.scope.as_deref());
    validate_scope(&scope).map_err(invalid_image)?;
    validate_name(&req.name).map_err(invalid_image)?;
    let base_arg = req.base.as_ref().map(|b| b.build_arg.as_str());
    let total_bytes = validate_files(&req.files, base_arg).map_err(invalid_image)?;
    let computed_tree = tree_id(&req.files).map_err(invalid_image)?;
    let file_paths: Vec<String> = req.files.keys().cloned().collect();
    let bundle = ImageFiles { files: req.files };
    let key = def_key(&scope, &req.name);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut defs, ver) = store::load_defs(host).await?;
        check_scope_limits(&defs, &scope, &req.name, total_bytes).map_err(invalid_image)?;
        let resolved_base =
            resolve_base_tag(&defs, &scope, req.base.as_ref()).map_err(invalid_image)?;
        let tag = image_tag(&req.name, &resolved_base, &computed_tree);
        let meta = ImageMeta {
            scope: scope.clone(),
            name: req.name.clone(),
            tree_id: computed_tree.clone(),
            tag: tag.clone(),
            base: req.base.clone(),
            files: file_paths.clone(),
            total_bytes,
            updated_at_secs: host.now_secs(),
        };
        defs.insert(key.clone(), meta);
        refresh_tags(&mut defs)?;
        let ops = vec![
            store::put_op(KEY_DEFS.to_owned(), &defs, Some(ver))?,
            store::put_op(files_key(&scope, &req.name), &bundle, None)?,
        ];
        if store::cas_batch(host, ops).await? {
            reconcile::schedule_reconcile(host, 0).await;
            return Ok(DefineRes {
                name: req.name,
                scope,
                tree_id: computed_tree,
                tag,
            });
        }
    }
    Err(store::cas_exhausted("define"))
}

fn refresh_tags(defs: &mut BTreeMap<String, ImageMeta>) -> Result<(), HostError> {
    let snapshot = defs.clone();
    for meta in defs.values_mut() {
        meta.tag = resolve_image_tag(&snapshot, meta).map_err(invalid_image)?;
    }
    Ok(())
}

async fn remove<H: Host + ?Sized>(host: &H, req: RemoveReq) -> Result<RemoveRes, HostError> {
    let scope = normalize_scope(req.scope.as_deref());
    let key = def_key(&scope, &req.name);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut defs, ver) = store::load_defs(host).await?;
        if defs.remove(&key).is_none() {
            return Ok(RemoveRes { removed: false });
        }
        let (mut builds, builds_ver) = store::load_builds(host).await?;
        builds.retain(|_, rec| !(rec.scope == scope && rec.name == req.name));
        let ops = vec![
            store::put_op(KEY_DEFS.to_owned(), &defs, Some(ver))?,
            store::delete_op(files_key(&scope, &req.name), None),
            store::put_op(KEY_BUILDS.to_owned(), &builds, Some(builds_ver))?,
        ];
        if store::cas_batch(host, ops).await? {
            return Ok(RemoveRes { removed: true });
        }
    }
    Err(store::cas_exhausted("remove"))
}

async fn get<H: Host + ?Sized>(host: &H, req: GetReq) -> Result<GetRes, HostError> {
    let scope = normalize_scope(req.scope.as_deref());
    let (defs, _) = store::load_defs(host).await?;
    let Some(mut meta) = defs.get(&def_key(&scope, &req.name)).cloned() else {
        return Ok(GetRes { definition: None });
    };
    meta.tag = resolve_image_tag(&defs, &meta).map_err(invalid_image)?;
    Ok(GetRes {
        definition: Some(meta),
    })
}

async fn list<H: Host + ?Sized>(host: &H, req: ListReq) -> Result<ListRes, HostError> {
    let (defs, _) = store::load_defs(host).await?;
    let mut images = Vec::new();
    for meta in defs.values() {
        if let Some(filter) = req.scope.as_deref()
            && meta.scope != filter
        {
            continue;
        }
        let mut resolved = meta.clone();
        resolved.tag = resolve_image_tag(&defs, meta).map_err(invalid_image)?;
        images.push(ImageSummary::from(&resolved));
    }
    Ok(ListRes { images })
}

async fn ensure<H: Host + ?Sized>(host: &H, req: EnsureReq) -> Result<EnsureRes, HostError> {
    let scope = normalize_scope(req.scope.as_deref());
    let (defs, _) = store::load_defs(host).await?;
    let Some(meta) = defs.get(&def_key(&scope, &req.name)) else {
        return Err(HostError::new(
            "not_found",
            format!("image '{}:{}' is not defined", scope, req.name),
        ));
    };
    let wanted_tag = resolve_image_tag(&defs, meta).map_err(invalid_image)?;
    let (builds, _) = store::load_builds(host).await?;
    let record = builds.get(&host_build_key(&req.host_id, &scope, &req.name));
    let (lease, _) = store::load_lease(host, &req.host_id).await?;
    let (state, last_error) =
        compute_ensure_state(&wanted_tag, record, lease.as_ref(), host.now_secs());
    if state == EnsureState::Ready {
        if req.verify_on_host && !podman::image_exists(host, &req.host_id, &wanted_tag).await? {
            let _ = store::clear_build(host, &req.host_id, &scope, &req.name).await;
            trigger_pending_build(host, &req.host_id, &scope, &req.name).await;
            return Ok(EnsureRes {
                ready: false,
                state: EnsureState::Missing,
                image_ref: wanted_tag,
                last_error: None,
            });
        }
        return Ok(EnsureRes {
            ready: true,
            state: EnsureState::Ready,
            image_ref: wanted_tag,
            last_error: None,
        });
    }
    if state == EnsureState::Missing {
        trigger_pending_build(host, &req.host_id, &scope, &req.name).await;
    }
    Ok(EnsureRes {
        ready: false,
        state,
        image_ref: wanted_tag,
        last_error,
    })
}

async fn trigger_pending_build<H: Host + ?Sized>(
    host: &H,
    host_id: &str,
    scope: &str,
    name: &str,
) {
    let _ = store::enqueue_pending(
        host,
        PendingTarget {
            host_id: host_id.to_owned(),
            scope: scope.to_owned(),
            name: name.to_owned(),
        },
    )
    .await;
    reconcile::schedule_reconcile(host, 0).await;
}

async fn status<H: Host + ?Sized>(host: &H, req: StatusReq) -> Result<StatusRes, HostError> {
    let (defs, _) = store::load_defs(host).await?;
    let (builds_map, _) = store::load_builds(host).await?;
    let now = host.now_secs();
    let mut builds = Vec::new();
    for rec in builds_map.values() {
        if !matches_filter(&req, &rec.scope, &rec.name, &rec.host_id) {
            continue;
        }
        let wanted_tag = defs
            .get(&def_key(&rec.scope, &rec.name))
            .and_then(|meta| resolve_image_tag(&defs, meta).ok())
            .unwrap_or_default();
        let current = !wanted_tag.is_empty() && rec.tag == wanted_tag && rec.last_error.is_none();
        builds.push(HostBuildStatus {
            host_id: rec.host_id.clone(),
            scope: rec.scope.clone(),
            name: rec.name.clone(),
            current,
            built_tag: Some(rec.tag.clone()),
            wanted_tag,
            built_at_secs: Some(rec.built_at_secs),
            last_error: rec.last_error.clone(),
        });
    }
    let active_leases = store::list_active_leases(host, now)
        .await?
        .into_iter()
        .filter(|lease| matches_filter(&req, &lease.scope, &lease.name, &lease.host_id))
        .collect();
    Ok(StatusRes {
        builds,
        active_leases,
    })
}

fn matches_filter(req: &StatusReq, scope: &str, name: &str, host_id: &str) -> bool {
    req.scope.as_deref().is_none_or(|s| s == scope)
        && req.name.as_deref().is_none_or(|n| n == name)
        && req.host_id.as_deref().is_none_or(|h| h == host_id)
}

async fn prune_host<H: Host + ?Sized>(
    host: &H,
    req: PruneHostReq,
) -> Result<PruneHostRes, HostError> {
    let removed =
        podman::prune_images(host, &req.host_id, &req.name_prefix, &req.keep_tags).await?;
    Ok(PruneHostRes { removed })
}

fn invalid_image(err: dyna_images_core::ImageError) -> HostError {
    HostError::new("invalid_image", err.to_string())
}
