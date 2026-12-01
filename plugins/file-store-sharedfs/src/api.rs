use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::runtime::{ComputeSessionReq, ComputeState, ComputeStatus, GetThreadRuntimeReq, ThreadRuntimeRes};
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::{Value, json};

use nacho_contracts::file_store::{
    AttachmentMeta, AttachmentRef, DeleteFileReq, GetMetaReq, ImportPathReq, MAX_FILE_BYTES,
    PutFileReq, ResolveForSessionReq, ResolveForSessionRes, ResolveLocalReq, ResolveLocalRes,
};
use crate::fs_ops::{
    confine_regular_file, copy_host_file_to_shared, generate_attachment_id, infer_mime_type,
    move_staged_to_shared, remove_owned_file, sanitize_filename, shell_quote, validate_rel_path,
    validate_token, write_bytes_to_shared,
};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::{
    CONFIG_KEY, CONFIG_NS, CONTAINER_SHARED_PREFIX, DEFAULT_SERVER_ROOT, FILE_STORE_NS,
    PODMAN_SERVICE, SERVICE, SHAREDFS_ASSIGN_PREFIX, SHAREDFS_CONFIG_KEY, SHAREDFS_NS,
};
use crate::store;
use crate::types::{DeleteFileRes, FileStoreSharedFsConfig, StoredFileRecord};

const BOX_COPY_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Deserialize)]
struct SharedFsRootConfig {
    #[serde(default)]
    server_root: Option<String>,
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "put" => encode(&put(host, decode(input)?).await?),
        "import_path" => encode(&import_path(host, decode(input)?).await?),
        "get_meta" => encode(&get_meta(host, decode(input)?).await?),
        "resolve_local" => encode(&resolve_local(host, decode(input)?).await?),
        "resolve_for_session" => encode(&resolve_for_session(host, decode(input)?).await?),
        "delete" => encode(&delete_file(host, decode(input)?).await?),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {SERVICE}.{method}"),
        )),
    }
}

async fn put<H: Host>(host: &H, req: PutFileReq) -> Result<AttachmentRef, HostError> {
    validate_token("scope_id", &req.scope_id)?;
    let safe_name = sanitize_filename(&req.name);
    let mime_type = resolve_mime(&req.mime_type, &safe_name);
    let cfg = load_config(host).await?;
    let server_root = resolve_server_root(host, &cfg).await?;
    let folder_id = resolve_folder_id(host, None, &req.scope_id).await?;
    let shared_root = shared_folder_path(&server_root, &folder_id);
    let id = generate_attachment_id()?;
    let (rel_path, size_bytes) = match (req.bytes_base64.as_deref(), req.staged_name.as_deref()) {
        (Some(b64), None) => {
            let bytes = STANDARD
                .decode(b64)
                .map_err(|err| HostError::new("invalid_input", format!("invalid base64: {err}")))?;
            write_bytes_to_shared(&shared_root, &id, &safe_name, &bytes)?
        }
        (None, Some(staged_name)) => {
            let staging_dir = cfg.staging_dir.as_deref().ok_or_else(|| {
                HostError::new(
                    "staging_not_configured",
                    "staging_dir is not configured for staged uploads",
                )
            })?;
            move_staged_to_shared(Path::new(staging_dir), staged_name, &shared_root, &id, &safe_name)?
        }
        _ => {
            return Err(HostError::new(
                "invalid_input",
                "provide exactly one of bytes_base64 or staged_name",
            ));
        }
    };
    let record = StoredFileRecord {
        id: id.clone(),
        scope_id: req.scope_id,
        folder_id,
        rel_path,
        name: safe_name,
        mime_type,
        size_bytes,
        created_at_ms: now_ms(),
    };
    store::put(host, FILE_STORE_NS, &id, &record).await?;
    Ok(to_attachment_ref(&record))
}

async fn import_path<H: Host>(host: &H, req: ImportPathReq) -> Result<AttachmentRef, HostError> {
    validate_token("scope_id", &req.scope_id)?;
    if req.path.is_empty() || req.path.contains('\0') {
        return Err(HostError::new("invalid_path", "path must be non-empty without NUL"));
    }
    let cfg = load_config(host).await?;
    let server_root = resolve_server_root(host, &cfg).await?;
    let session_hint = (!req.session_id.trim().is_empty()).then_some(req.session_id.as_str());
    let folder_id = resolve_folder_id(host, session_hint, &req.scope_id).await?;
    let shared_root = shared_folder_path(&server_root, &folder_id);
    let id = generate_attachment_id()?;
    let (rel_path, safe_name, size_bytes) = if let Some(rel) = req.path.strip_prefix(CONTAINER_SHARED_PREFIX) {
        import_shared_zero_copy(&shared_root, rel)?
    } else {
        import_private_path(host, &req.session_id, &req.path, &shared_root, &id).await?
    };
    let mime_type = infer_mime_type(&safe_name);
    let record = StoredFileRecord {
        id: id.clone(),
        scope_id: req.scope_id,
        folder_id,
        rel_path,
        name: safe_name,
        mime_type,
        size_bytes,
        created_at_ms: now_ms(),
    };
    store::put(host, FILE_STORE_NS, &id, &record).await?;
    Ok(to_attachment_ref(&record))
}

fn import_shared_zero_copy(shared_root: &Path, rel: &str) -> Result<(String, String, u64), HostError> {
    let normalized = validate_rel_path(rel)?;
    let (_, size_bytes) = confine_regular_file(shared_root, &normalized)?;
    if size_bytes > MAX_FILE_BYTES {
        return Err(HostError::new(
            "payload_too_large",
            format!("file exceeds {MAX_FILE_BYTES} byte limit"),
        ));
    }
    let safe_name = sanitize_filename(rel);
    let rel_str = normalized.to_string_lossy().into_owned();
    Ok((rel_str, safe_name, size_bytes))
}

async fn import_private_path<H: Host>(
    host: &H,
    session_id: &str,
    src_path: &str,
    shared_root: &Path,
    id: &str,
) -> Result<(String, String, u64), HostError> {
    let safe_name = sanitize_filename(src_path);
    if !session_id.trim().is_empty() && is_boxed_session(host, session_id).await {
        stage_from_box(host, session_id, src_path, id, &safe_name).await?;
        let rel_path = format!("attachments/{id}/{safe_name}");
        let verified = confine_regular_file(shared_root, Path::new(&rel_path));
        match verified {
            Ok((_, size_bytes)) if size_bytes <= MAX_FILE_BYTES => {
                return Ok((rel_path, safe_name, size_bytes));
            }
            Ok(_) => {
                remove_owned_file(shared_root, id, &rel_path);
                return Err(HostError::new(
                    "payload_too_large",
                    format!("file exceeds {MAX_FILE_BYTES} byte limit"),
                ));
            }
            Err(err) => {
                let _ = fs::remove_dir_all(shared_root.join("attachments").join(id));
                return Err(err);
            }
        }
    }
    let (rel_path, size_bytes) =
        copy_host_file_to_shared(Path::new(src_path), shared_root, id, &safe_name)?;
    Ok((rel_path, safe_name, size_bytes))
}

async fn stage_from_box<H: Host>(
    host: &H,
    session_id: &str,
    src_path: &str,
    id: &str,
    safe_name: &str,
) -> Result<(), HostError> {
    let dst_dir = format!("{CONTAINER_SHARED_PREFIX}attachments/{id}");
    let dst_path = format!("{dst_dir}/{safe_name}");
    let command = format!(
        "src={}; dst={}; [ -f \"$src\" ] && [ ! -L \"$src\" ] || {{ echo 'source must be a regular file' >&2; exit 2; }}; size=$(stat -c %s \"$src\" 2>/dev/null || stat -f %z \"$src\") || exit 1; [ \"$size\" -le {MAX_FILE_BYTES} ] || {{ echo 'file exceeds size limit' >&2; exit 3; }}; mkdir -p -- {} && cp -- \"$src\" \"$dst\"",
        shell_quote(src_path),
        shell_quote(&dst_path),
        shell_quote(&dst_dir),
    );
    let shell_req = ShellRunReq {
        cwd: "/".to_owned(),
        command,
        timeout_ms: Some(BOX_COPY_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let req = json!({
        "session_id": session_id,
        "service": services::SHELL_LOCAL,
        "method": "run",
        "payload": shell_req,
    });
    let res: ShellRunRes = call_json(host, PODMAN_SERVICE, "box_call_service", &req).await?;
    if res.exit_code == 0 {
        return Ok(());
    }
    let detail = if !res.stderr.trim().is_empty() {
        res.stderr.trim().to_owned()
    } else if !res.stdout.trim().is_empty() {
        res.stdout.trim().to_owned()
    } else {
        format!("box copy exited with status {}", res.exit_code)
    };
    let code = match res.exit_code {
        2 => "invalid_path",
        3 => "payload_too_large",
        _ => "import_failed",
    };
    Err(HostError::new(code, detail))
}

async fn get_meta<H: Host>(host: &H, req: GetMetaReq) -> Result<AttachmentMeta, HostError> {
    let record = load_record(host, &req.id).await?;
    Ok(AttachmentMeta {
        id: record.id,
        scope_id: record.scope_id,
        name: record.name,
        mime_type: record.mime_type,
        size_bytes: record.size_bytes,
        created_at_ms: record.created_at_ms,
    })
}

async fn resolve_local<H: Host>(host: &H, req: ResolveLocalReq) -> Result<ResolveLocalRes, HostError> {
    let (record, host_path) = resolve_record_host_path(host, &req.id).await?;
    Ok(ResolveLocalRes {
        host_path,
        name: record.name,
        mime_type: record.mime_type,
        size_bytes: record.size_bytes,
    })
}

async fn resolve_for_session<H: Host>(
    host: &H,
    req: ResolveForSessionReq,
) -> Result<ResolveForSessionRes, HostError> {
    let (record, host_path) = resolve_record_host_path(host, &req.id).await?;
    let session_path = if !req.session_id.trim().is_empty() && is_boxed_session(host, &req.session_id).await {
        format!("{CONTAINER_SHARED_PREFIX}{}", record.rel_path)
    } else {
        host_path.clone()
    };
    Ok(ResolveForSessionRes {
        session_path,
        host_path,
        name: record.name,
        mime_type: record.mime_type,
        size_bytes: record.size_bytes,
    })
}

async fn delete_file<H: Host>(host: &H, req: DeleteFileReq) -> Result<DeleteFileRes, HostError> {
    validate_token("id", &req.id)?;
    let Some(record) = store::get::<H, StoredFileRecord>(host, FILE_STORE_NS, &req.id).await? else {
        return Ok(DeleteFileRes { deleted: false });
    };
    store::delete(host, FILE_STORE_NS, &req.id).await?;
    let cfg = load_config(host).await?;
    let server_root = resolve_server_root(host, &cfg).await?;
    let shared_root = shared_folder_path(&server_root, &record.folder_id);
    remove_owned_file(&shared_root, &record.id, &record.rel_path);
    Ok(DeleteFileRes { deleted: true })
}

async fn resolve_record_host_path<H: Host>(
    host: &H,
    id: &str,
) -> Result<(StoredFileRecord, String), HostError> {
    let record = load_record(host, id).await?;
    let cfg = load_config(host).await?;
    let server_root = resolve_server_root(host, &cfg).await?;
    let shared_root = shared_folder_path(&server_root, &record.folder_id);
    let rel = validate_rel_path(&record.rel_path)?;
    let (canon_file, _) = confine_regular_file(&shared_root, &rel)?;
    Ok((record, canon_file.to_string_lossy().into_owned()))
}

async fn load_record<H: Host>(host: &H, id: &str) -> Result<StoredFileRecord, HostError> {
    validate_token("id", id)?;
    store::get(host, FILE_STORE_NS, id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("attachment '{id}' not found")))
}

async fn is_boxed_session<H: Host>(host: &H, session_id: &str) -> bool {
    let runtime_req = GetThreadRuntimeReq {
        session_id: session_id.to_owned(),
    };
    if let Ok(res) = call_json::<_, _, ThreadRuntimeRes>(
        host,
        services::RUNTIMES,
        "get_thread_runtime",
        &runtime_req,
    )
    .await
    {
        let rt = res.runtime_id.trim();
        if rt == "podman" {
            return true;
        }
        if rt == "local" {
            return false;
        }
    }
    let status_req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    matches!(
        call_json::<_, _, ComputeStatus>(host, PODMAN_SERVICE, "compute_status", &status_req).await,
        Ok(status) if status.state != ComputeState::None
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

async fn load_config<H: Host>(host: &H) -> Result<FileStoreSharedFsConfig, HostError> {
    Ok(store::get(host, CONFIG_NS, CONFIG_KEY)
        .await?
        .unwrap_or_default())
}

async fn resolve_server_root<H: Host>(
    host: &H,
    cfg: &FileStoreSharedFsConfig,
) -> Result<String, HostError> {
    if let Some(root) = cfg.server_root.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(root.to_owned());
    }
    if let Some(sharedfs_cfg) =
        store::get::<H, SharedFsRootConfig>(host, SHAREDFS_NS, SHAREDFS_CONFIG_KEY).await?
        && let Some(root) = sharedfs_cfg.server_root.filter(|s| !s.trim().is_empty())
    {
        return Ok(root);
    }
    Ok(DEFAULT_SERVER_ROOT.to_owned())
}

async fn resolve_folder_id<H: Host>(
    host: &H,
    session_id: Option<&str>,
    scope_id: &str,
) -> Result<String, HostError> {
    if let Some(sid) = session_id {
        let key = format!("{SHAREDFS_ASSIGN_PREFIX}{sid}");
        if let Some(folder_id) = store::get::<H, String>(host, SHAREDFS_NS, &key).await? {
            validate_token("folder_id", &folder_id)?;
            return Ok(folder_id);
        }
    }
    let scope_key = format!("{SHAREDFS_ASSIGN_PREFIX}{scope_id}");
    if let Some(folder_id) = store::get::<H, String>(host, SHAREDFS_NS, &scope_key).await? {
        validate_token("folder_id", &folder_id)?;
        return Ok(folder_id);
    }
    Ok(scope_id.to_owned())
}

fn shared_folder_path(server_root: &str, folder_id: &str) -> PathBuf {
    PathBuf::from(server_root.trim_end_matches('/'))
        .join(folder_id)
        .join("shared")
}

fn resolve_mime(requested: &str, safe_name: &str) -> String {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        infer_mime_type(safe_name)
    } else {
        trimmed.to_owned()
    }
}

fn to_attachment_ref(record: &StoredFileRecord) -> AttachmentRef {
    AttachmentRef {
        id: record.id.clone(),
        name: record.name.clone(),
        mime_type: record.mime_type.clone(),
        size_bytes: record.size_bytes,
    }
}
