use nacho_contracts::projects::{
    GetSessionProjectReq, GitChangedFile, ListProjectsRes, LocalFsListReq, LocalFsListRes,
    LocalFsReadReq, LocalFsReadRes, LocalFsWriteReq, ProjectInfo, SessionProjectRes, ShellRunReq,
    ShellRunRes,
};
use nacho_contracts::runtime::PullChangesRes;
use nacho_contracts::services;
use serde_json::Value;

use crate::api::BoxRecord;
use crate::client;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{NAMESPACE, WORKSPACE_PATH};
use crate::podman;
use crate::store;

const MAX_TOTAL_FILES: usize = 1_500;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_SINGLE_FILE_BYTES: u64 = 256 * 1024;
const GIT_TIMEOUT_MS: u64 = 25_000;

pub(crate) async fn sync_project_workspace<H: Host>(
    host: &H,
    record: &BoxRecord,
    session_id: &str,
) {
    let Some(project) = active_project(host, session_id).await else {
        return;
    };
    let fp_key = format!("sync_fp:{session_id}");
    let current_fp = compute_repo_fingerprint(host, &project).await;
    if fingerprint_matches(host, &fp_key, current_fp.as_deref()).await {
        return;
    }
    let paths = collect_project_paths(host, &project).await;
    if push_files_to_box(host, record, session_id, &project.root_path, &paths).await {
        save_fingerprint(host, &fp_key, current_fp.as_deref()).await;
    }
}

pub(crate) async fn pull_changes<H: Host>(
    host: &H,
    record: &BoxRecord,
    session_id: &str,
) -> Result<PullChangesRes, HostError> {
    let Some(project) = active_project(host, session_id).await else {
        return Err(HostError::new(
            "no_project",
            "No active local project to pull Podman changes into",
        ));
    };
    let git_status =
        client::remote_git_status(host, record.local_port, &record.token, session_id).await;
    let (applied, deleted) = if git_status.is_repo {
        pull_git_changes(
            host,
            record,
            session_id,
            &project.root_path,
            git_status.files,
        )
        .await?
    } else {
        let files = pull_plain_changes(host, record, session_id, &project.root_path).await?;
        (files, Vec::new())
    };
    let message = if applied.is_empty() && deleted.is_empty() {
        Some("Podman workspace has no changes to pull.".to_owned())
    } else {
        Some(format!(
            "Pulled {} modified and {} deleted file(s) from Podman.",
            applied.len(),
            deleted.len()
        ))
    };
    Ok(PullChangesRes {
        applied_files: applied,
        deleted_files: deleted,
        message,
    })
}

async fn pull_git_changes<H: Host>(
    host: &H,
    record: &BoxRecord,
    session_id: &str,
    project_root: &str,
    files: Vec<GitChangedFile>,
) -> Result<(Vec<String>, Vec<String>), HostError> {
    let mut applied = Vec::new();
    let mut deleted = Vec::new();
    for entry in files {
        let (pull_path, delete_path) = classify_git_change(&entry);
        if let Some(path) = pull_path
            && is_safe_rel(path)
            && is_syncable_path(path)
            && pull_remote_file(host, record, session_id, project_root, path).await?
        {
            applied.push(path.to_owned());
        }
        if let Some(path) = delete_path
            && is_safe_rel(path)
            && delete_local_file(host, project_root, path).await
        {
            deleted.push(path.to_owned());
        }
    }
    Ok((applied, deleted))
}

fn classify_git_change(entry: &GitChangedFile) -> (Option<&str>, Option<&str>) {
    let status = entry.status.trim();
    if matches!(status, "D" | "DD" | "MD" | "AD") {
        return (None, Some(entry.path.as_str()));
    }
    if status.starts_with('R')
        && let Some((old, new)) = entry.path.split_once(" -> ")
    {
        return (Some(new.trim()), Some(old.trim()));
    }
    (Some(entry.path.as_str()), None)
}

async fn pull_plain_changes<H: Host>(
    host: &H,
    record: &BoxRecord,
    session_id: &str,
    project_root: &str,
) -> Result<Vec<String>, HostError> {
    let url = client::box_endpoint(record.local_port, session_id, "service/service.fs_local/list");
    let list_req = LocalFsListReq {
        root: WORKSPACE_PATH.to_owned(),
        path: String::new(),
        limit: Some(MAX_TOTAL_FILES),
    };
    let listed: LocalFsListRes = client::post_json(host, &record.token, &url, &list_req).await?;
    let mut applied = Vec::new();
    for entry in listed.entries {
        if entry.is_dir
            || entry.size_bytes > MAX_SINGLE_FILE_BYTES
            || !is_safe_rel(&entry.path)
            || !is_syncable_path(&entry.path)
        {
            continue;
        }
        if pull_remote_file(host, record, session_id, project_root, &entry.path).await? {
            applied.push(entry.path);
        }
    }
    Ok(applied)
}

async fn pull_remote_file<H: Host>(
    host: &H,
    record: &BoxRecord,
    session_id: &str,
    project_root: &str,
    path: &str,
) -> Result<bool, HostError> {
    let Some(content) = read_remote_file(host, record, session_id, path).await else {
        return Ok(false);
    };
    if content.len() as u64 > MAX_SINGLE_FILE_BYTES {
        return Ok(false);
    }
    let write_req = LocalFsWriteReq {
        root: project_root.to_owned(),
        path: path.to_owned(),
        content,
    };
    call_void(host, services::FS_LOCAL, "write", &write_req).await?;
    Ok(true)
}

async fn delete_local_file<H: Host>(host: &H, project_root: &str, path: &str) -> bool {
    let cmd = format!("rm -f -- {}", podman::shell_quote(path));
    run_local_shell(host, project_root, &cmd).await.is_ok()
}

async fn push_files_to_box<H: Host>(
    host: &H,
    record: &BoxRecord,
    session_id: &str,
    project_root: &str,
    paths: &[String],
) -> bool {
    if paths.is_empty() {
        return false;
    }
    let write_url = client::box_endpoint(
        record.local_port,
        session_id,
        "service/service.fs_local/write",
    );
    let mut total_bytes = 0_usize;
    let mut failed: Vec<&str> = Vec::new();
    let mut skipped: Vec<&str> = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let Some(content) = read_local_file(host, project_root, path).await else {
            failed.push(path);
            continue;
        };
        if content.len() as u64 > MAX_SINGLE_FILE_BYTES {
            skipped.push(path);
            continue;
        }
        if total_bytes + content.len() > MAX_TOTAL_BYTES {
            skipped.extend(paths[index..].iter().map(String::as_str));
            break;
        }
        total_bytes += content.len();
        let req = LocalFsWriteReq {
            root: WORKSPACE_PATH.to_owned(),
            path: path.clone(),
            content,
        };
        if client::post_json::<_, _, Value>(host, &record.token, &write_url, &req)
            .await
            .is_err()
        {
            failed.push(path);
        }
    }
    if !skipped.is_empty() {
        host.log(
            "warn",
            &format!(
                "workspace sync for {session_id} left out {} file(s) over the size limits, e.g. {}",
                skipped.len(),
                first_paths(&skipped)
            ),
        );
    }
    if !failed.is_empty() {
        host.log(
            "warn",
            &format!(
                "workspace sync for {session_id} failed for {} file(s), e.g. {}",
                failed.len(),
                first_paths(&failed)
            ),
        );
    }
    failed.is_empty()
}

fn first_paths(paths: &[&str]) -> String {
    paths.iter().take(5).copied().collect::<Vec<_>>().join(", ")
}

async fn collect_project_paths<H: Host>(host: &H, project: &ProjectInfo) -> Vec<String> {
    if let Ok(raw) = run_local_shell(
        host,
        &project.root_path,
        "git ls-files --cached --others --exclude-standard",
    )
    .await
    {
        let mut paths: Vec<String> = raw
            .lines()
            .map(str::trim)
            .filter(|p| !p.is_empty() && is_safe_rel(p) && is_syncable_path(p))
            .map(str::to_owned)
            .collect();
        if paths.len() > MAX_TOTAL_FILES {
            let left_out: Vec<&str> =
                paths[MAX_TOTAL_FILES..].iter().map(String::as_str).collect();
            host.log(
                "warn",
                &format!(
                    "workspace sync left out {} file(s) past the {MAX_TOTAL_FILES}-file limit, e.g. {}",
                    left_out.len(),
                    first_paths(&left_out)
                ),
            );
            paths.truncate(MAX_TOTAL_FILES);
        }
        if !paths.is_empty() {
            return paths;
        }
    }
    let list_req = LocalFsListReq {
        root: project.root_path.clone(),
        path: String::new(),
        limit: Some(MAX_TOTAL_FILES),
    };
    let Ok(listed) =
        call_json::<_, _, LocalFsListRes>(host, services::FS_LOCAL, "list", &list_req).await
    else {
        return Vec::new();
    };
    listed
        .entries
        .into_iter()
        .filter(|e| {
            !e.is_dir
                && e.size_bytes <= MAX_SINGLE_FILE_BYTES
                && is_safe_rel(&e.path)
                && is_syncable_path(&e.path)
        })
        .map(|e| e.path)
        .collect()
}

async fn compute_repo_fingerprint<H: Host>(host: &H, project: &ProjectInfo) -> Option<String> {
    let raw = run_local_shell(
        host,
        &project.root_path,
        "git rev-parse HEAD 2>/dev/null; printf '\\n--\\n'; git status --porcelain -uall 2>/dev/null",
    )
    .await
    .ok()?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in project.id.as_bytes().iter().chain(raw.as_bytes()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{}:{hash:016x}", project.id))
}

async fn fingerprint_matches<H: Host>(host: &H, key: &str, fp: Option<&str>) -> bool {
    let Some(fp) = fp else {
        return false;
    };
    store::get::<_, String>(host, NAMESPACE, key)
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some(fp)
}

async fn save_fingerprint<H: Host>(host: &H, key: &str, fp: Option<&str>) {
    if let Some(fp) = fp {
        let _ = store::put(host, NAMESPACE, key, &fp.to_owned()).await;
    }
}

async fn active_project<H: Host>(host: &H, session_id: &str) -> Option<ProjectInfo> {
    let req = GetSessionProjectReq {
        session_id: session_id.to_owned(),
    };
    if let Ok(res) =
        call_json::<_, _, SessionProjectRes>(host, services::PROJECTS, "get_session_project", &req)
            .await
        && let Some(project) = res.project
    {
        return Some(project);
    }
    let list: ListProjectsRes = call_json(host, services::PROJECTS, "list", &Value::Null)
        .await
        .ok()?;
    let active_id = list.active_project_id.as_deref()?;
    list.projects.into_iter().find(|p| p.id == active_id)
}

async fn read_local_file<H: Host>(host: &H, root: &str, path: &str) -> Option<String> {
    let req = LocalFsReadReq {
        root: root.to_owned(),
        path: path.to_owned(),
        start_line: None,
        end_line: None,
        full: true,
    };
    call_json::<_, _, LocalFsReadRes>(host, services::FS_LOCAL, "read", &req)
        .await
        .ok()
        .map(|res| res.content)
}

async fn read_remote_file<H: Host>(
    host: &H,
    record: &BoxRecord,
    session_id: &str,
    path: &str,
) -> Option<String> {
    let url = client::box_endpoint(record.local_port, session_id, "service/service.fs_local/read");
    let req = LocalFsReadReq {
        root: WORKSPACE_PATH.to_owned(),
        path: path.to_owned(),
        start_line: None,
        end_line: None,
        full: true,
    };
    client::post_json::<_, _, LocalFsReadRes>(host, &record.token, &url, &req)
        .await
        .ok()
        .map(|res| res.content)
}

async fn run_local_shell<H: Host>(
    host: &H,
    root: &str,
    command: &str,
) -> Result<String, HostError> {
    let req = ShellRunReq {
        cwd: root.to_owned(),
        command: command.to_owned(),
        timeout_ms: Some(GIT_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req).await?;
    if res.exit_code == 0 {
        Ok(res.stdout)
    } else {
        Err(HostError::new("shell_failed", res.stderr))
    }
}

fn is_syncable_path(path: &str) -> bool {
    let skip_dirs = ["target/", ".git/", "node_modules/", "build/", "dist/"];
    if skip_dirs
        .iter()
        .any(|dir| path.starts_with(dir) || path.contains(&format!("/{dir}")))
    {
        return false;
    }
    let skip_exts = [
        ".wasm", ".png", ".jpg", ".jpeg", ".gif", ".ico", ".sqlite", ".db", ".pdf", ".zip",
        ".tar", ".gz", ".rlib", ".so", ".dylib", ".dll", ".exe",
    ];
    !skip_exts.iter().any(|ext| path.ends_with(ext))
}

fn is_safe_rel(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path.split(['/', '\\']).any(|seg| seg == ".." || seg == ".git")
}
