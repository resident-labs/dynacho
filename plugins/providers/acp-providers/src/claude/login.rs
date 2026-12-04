use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{PendingSignIn, SignInFinishReq, SignInStep};
use runtime_process::{AgentProcess, ProcessGuard, ProcessRuntime, ProcessSpawnSpec};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex as AsyncMutex;

use crate::claude::config::{
    CLAUDE_STATE_FILE, CREDENTIALS_FILE, build_clean_env, ensure_private_dir, write_atomic_private,
};
use crate::host::{HostError, random_hex};

const ALLOWED_AUTH_PREFIXES: [&str; 3] = [
    "https://claude.ai/",
    "https://claude.com/",
    "https://console.anthropic.com/",
];
const MAX_CRED_BYTES: u64 = 1024 * 1024;
const MAX_URL_LEN: usize = 16_384;
const MAX_CODE_LEN: usize = 2048;
const MAX_ACCOUNT_ID_LEN: usize = 64;
const FIND_LINK_TIMEOUT: Duration = Duration::from_secs(30);
const FINISH_TIMEOUT: Duration = Duration::from_secs(30);

struct ActiveClaudeLogin {
    pending: PendingSignIn,
    scratch_dir: PathBuf,
    guard: Arc<dyn ProcessGuard>,
    stdin: Option<Box<dyn AsyncWrite + Send + Unpin>>,
}

#[derive(Default)]
pub struct ClaudeLoginManager {
    active: AsyncMutex<Option<ActiveClaudeLogin>>,
    snapshot: Mutex<Option<PendingSignIn>>,
}

impl ClaudeLoginManager {
    pub fn pending(&self) -> Option<PendingSignIn> {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn start_login(
        &self,
        runtime: &dyn ProcessRuntime,
        binary: &Path,
        data_dir: &Path,
        reconnect_account_id: Option<String>,
    ) -> Result<PendingSignIn, HostError> {
        let valid_reconnect = validate_reconnect_id(reconnect_account_id.as_deref())?;
        let mut guard = self.active.lock().await;
        if let Some(prev) = guard.take() {
            cleanup_login(prev).await;
        }
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let attempt_id = format!("claude_login_{}", random_hex(8)?);
        let scratch_dir = data_dir.join(super::PROVIDER_ID).join(&attempt_id);
        let cwd = scratch_dir.join("cwd");
        let tmp = scratch_dir.join("tmp");
        ensure_private_dir(&cwd)?;
        ensure_private_dir(&tmp)?;
        let proc = spawn_login(runtime, binary, &scratch_dir, &cwd, &tmp).await?;
        let stderr = match proc.stderr {
            Some(err) => err,
            None => {
                let _ = proc.guard.kill().await;
                let _ = fs::remove_dir_all(&scratch_dir);
                return Err(HostError::new("claude_spawn", "missing login stderr"));
            }
        };
        let auth_url = match read_auth_url(proc.stdout, stderr).await {
            Ok(url) => url,
            Err(err) => {
                let _ = proc.guard.kill().await;
                let _ = fs::remove_dir_all(&scratch_dir);
                return Err(err);
            }
        };
        let pending = PendingSignIn {
            attempt_id,
            provider_id: super::PROVIDER_ID.to_owned(),
            reconnect_account_id: valid_reconnect,
            step: SignInStep::OAuthLink {
                auth_url,
                instructions: "Open the link, sign in to Claude, then paste the verification code."
                    .to_owned(),
                placeholder: "Paste authentication code".to_owned(),
            },
        };
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(pending.clone());
        *guard = Some(ActiveClaudeLogin {
            pending: pending.clone(),
            scratch_dir,
            guard: proc.guard,
            stdin: Some(proc.stdin),
        });
        Ok(pending)
    }

    pub async fn finish_login(
        &self,
        req: &SignInFinishReq,
        data_dir: &Path,
    ) -> Result<(String, Option<String>, String), HostError> {
        let mut guard = self.active.lock().await;
        let Some(active) = guard.as_ref() else {
            return Err(HostError::new("no_attempt", "no Claude Code sign-in is waiting"));
        };
        if active.pending.attempt_id != req.attempt_id {
            return Err(HostError::new(
                "no_attempt",
                "sign-in attempt id does not match",
            ));
        }
        let Some(code) = validate_paste(&req.input) else {
            return Err(HostError::new(
                "invalid_paste",
                "that is not a valid Claude authentication code",
            ));
        };
        let mut active = guard
            .take()
            .ok_or_else(|| HostError::new("no_attempt", "no Claude Code sign-in is waiting"))?;
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        complete_login(&mut active, &code, data_dir, req.label.clone()).await
    }

    pub async fn cancel_login(&self, attempt_id: &str) -> Result<(), HostError> {
        let mut guard = self.active.lock().await;
        let matches = guard
            .as_ref()
            .is_some_and(|a| a.pending.attempt_id == attempt_id);
        if matches && let Some(prev) = guard.take() {
            *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            cleanup_login(prev).await;
        }
        Ok(())
    }
}

async fn complete_login(
    active: &mut ActiveClaudeLogin,
    code: &str,
    data_dir: &Path,
    label: Option<String>,
) -> Result<(String, Option<String>, String), HostError> {
    if let Some(mut stdin) = active.stdin.take() {
        let _ = stdin.write_all(format!("{code}\n").as_bytes()).await;
        let _ = stdin.flush().await;
    }
    let status = tokio::time::timeout(FINISH_TIMEOUT, active.guard.wait()).await;
    let ok = matches!(status, Ok(Ok(true)));
    if !ok {
        let _ = active.guard.kill().await;
        let _ = fs::remove_dir_all(&active.scratch_dir);
        return Err(HostError::new(
            "signin_failed",
            "Claude Code sign-in did not complete successfully",
        ));
    }
    let account_id = match active.pending.reconnect_account_id.clone() {
        Some(existing) if !existing.trim().is_empty() => existing,
        _ => format!("claude_{}", random_hex(6)?),
    };
    let dst_dir = data_dir
        .join(super::PROVIDER_ID)
        .join("accounts")
        .join(&account_id);
    let copied = copy_credentials(&active.scratch_dir, &dst_dir);
    let _ = fs::remove_dir_all(&active.scratch_dir);
    copied?;
    let identity = read_account_email(&dst_dir);
    Ok((account_id, label, identity))
}

pub fn read_account_email(account_dir: &Path) -> String {
    for file in [CLAUDE_STATE_FILE, CREDENTIALS_FILE] {
        let Ok(bytes) = fs::read(account_dir.join(file)) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if let Some(email) = non_empty_str(
            parsed
                .get("oauthAccount")
                .and_then(|o| o.get("emailAddress")),
        )
        .or_else(|| non_empty_str(parsed.get("email")))
        {
            return email;
        }
    }
    String::new()
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn copy_credentials(scratch_dir: &Path, dst_dir: &Path) -> Result<(), HostError> {
    ensure_private_dir(dst_dir)?;
    copy_private_file(
        &scratch_dir.join(CREDENTIALS_FILE),
        &dst_dir.join(CREDENTIALS_FILE),
    )?;
    let state_src = scratch_dir.join(CLAUDE_STATE_FILE);
    if state_src.is_file() {
        let _ = copy_private_file(&state_src, &dst_dir.join(CLAUDE_STATE_FILE));
    }
    Ok(())
}

fn copy_private_file(src: &Path, dst: &Path) -> Result<(), HostError> {
    let meta = fs::symlink_metadata(src)
        .map_err(|_| HostError::new("missing_credentials", "no Claude credentials file written"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(HostError::new(
            "invalid_credentials",
            "credentials path must be a regular file",
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_CRED_BYTES {
        return Err(HostError::new(
            "invalid_credentials",
            "credentials file is empty or exceeds 1 MiB",
        ));
    }
    let bytes = fs::read(src).map_err(|err| HostError::new("cred_read", err.to_string()))?;
    write_atomic_private(dst, &bytes)
}

async fn spawn_login(
    runtime: &dyn ProcessRuntime,
    binary: &Path,
    scratch: &Path,
    cwd: &Path,
    tmp: &Path,
) -> Result<AgentProcess, HostError> {
    let base: Vec<(String, String)> = std::env::vars().collect();
    let env = build_clean_env(&base, scratch, tmp, true);
    runtime
        .spawn(ProcessSpawnSpec {
            program: binary.to_path_buf(),
            args: vec!["auth".to_owned(), "login".to_owned()],
            env,
            env_remove: Vec::new(),
            clear_env: true,
            cwd: Some(cwd.to_path_buf()),
            capture_stderr: true,
        })
        .await
        .map_err(|err| HostError::new("claude_spawn", err.to_string()))
}

async fn read_auth_url<R1: AsyncRead + Unpin, R2: AsyncRead + Unpin>(
    stdout: R1,
    stderr: R2,
) -> Result<String, HostError> {
    let mut out_lines = BufReader::new(stdout).lines();
    let mut err_lines = BufReader::new(stderr).lines();
    let mut out_open = true;
    let mut err_open = true;
    let read = async {
        while out_open || err_open {
            let line = tokio::select! {
                res = out_lines.next_line(), if out_open => match res {
                    Ok(Some(l)) => l,
                    _ => { out_open = false; continue; }
                },
                res = err_lines.next_line(), if err_open => match res {
                    Ok(Some(l)) => l,
                    _ => { err_open = false; continue; }
                },
            };
            if let Some(url) = extract_auth_url(&line) {
                return Ok(url);
            }
        }
        Err(HostError::new(
            "invalid_auth_url",
            "Claude Code exited before printing a sign-in link",
        ))
    };
    tokio::time::timeout(FIND_LINK_TIMEOUT, read)
        .await
        .map_err(|_| HostError::new("signin_timeout", "timed out waiting for sign-in link"))?
}

pub fn extract_auth_url(line: &str) -> Option<String> {
    for token in line.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| matches!(c, '<' | '>' | '"' | '\'' | '(' | ')'));
        if validate_auth_url(cleaned) {
            return Some(cleaned.to_owned());
        }
    }
    None
}

pub fn validate_auth_url(raw: &str) -> bool {
    if raw.len() > MAX_URL_LEN || raw.chars().any(char::is_whitespace) {
        return false;
    }
    if !ALLOWED_AUTH_PREFIXES.iter().any(|p| raw.starts_with(p)) {
        return false;
    }
    let authority = raw
        .strip_prefix("https://")
        .and_then(|s| s.split('/').next())
        .unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

pub fn validate_paste(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() || value.len() > MAX_CODE_LEN {
        return None;
    }
    let valid = value.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'~' | b'-' | b'#' | b'=')
    });
    valid.then(|| value.to_owned())
}

fn validate_reconnect_id(raw: Option<&str>) -> Result<Option<String>, HostError> {
    let Some(id) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let valid = id.len() <= MAX_ACCOUNT_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if !valid {
        return Err(HostError::new(
            "invalid_account_id",
            format!("invalid reconnect_account_id '{id}'"),
        ));
    }
    Ok(Some(id.to_owned()))
}

async fn cleanup_login(active: ActiveClaudeLogin) {
    let _ = active.guard.kill().await;
    let _ = fs::remove_dir_all(&active.scratch_dir);
}
