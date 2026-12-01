use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use dyna_accounts_contracts::{PendingSignIn, SignInFinishReq, SignInStep};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex as AsyncMutex;

use crate::agy::config::{APP_DATA_DIR, acp_args, build_clean_env};
use crate::host::{HostError, random_hex};

pub const REDIRECT_URI: &str = "https://antigravity.google/oauth-callback";
pub const TOKEN_FILE: &str = "antigravity-oauth-token";
const AUTH_URL_PREFIX: &str = "https://accounts.google.com/o/oauth2/auth?";
const CALLBACK_PREFIX: &str = "https://antigravity.google/oauth-callback?";
const MAX_TOKEN_BYTES: u64 = 1024 * 1024;
const MAX_URL_LEN: usize = 16_384;
const MAX_CODE_LEN: usize = 2048;
const MAX_STATE_LEN: usize = 512;
const FIND_LINK_TIMEOUT: Duration = Duration::from_secs(30);
const FINISH_TIMEOUT: Duration = Duration::from_secs(30);

struct ActiveLogin {
    pending: PendingSignIn,
    state: String,
    scratch_dir: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
}

#[derive(Default)]
pub struct LoginManager {
    active: AsyncMutex<Option<ActiveLogin>>,
    snapshot: Mutex<Option<PendingSignIn>>,
}

impl LoginManager {
    pub fn pending(&self) -> Option<PendingSignIn> {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn start_login(
        &self,
        binary: &Path,
        data_dir: &Path,
        reconnect_account_id: Option<String>,
    ) -> Result<PendingSignIn, HostError> {
        validate_reconnect_id(reconnect_account_id.as_deref())?;
        let mut guard = self.active.lock().await;
        if let Some(prev) = guard.take() {
            cleanup_login(prev).await;
        }
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let attempt_id = format!("agy_login_{}", random_hex(8)?);
        let scratch_dir = data_dir.join("antigravity").join(&attempt_id);
        let cwd = scratch_dir.join("cwd");
        let tmp = scratch_dir.join("tmp");
        create_private_dir(&cwd)?;
        create_private_dir(&tmp)?;
        let (mut child, stdin, stdout) = spawn_login(binary, &scratch_dir, &cwd, &tmp)?;
        let auth_url = match read_auth_url(stdout).await {
            Ok(url) => url,
            Err(err) => {
                let _ = child.kill().await;
                let _ = fs::remove_dir_all(&scratch_dir);
                return Err(err);
            }
        };
        let Some(state) = validate_auth_url(&auth_url) else {
            let _ = child.kill().await;
            let _ = fs::remove_dir_all(&scratch_dir);
            return Err(HostError::new(
                "invalid_auth_url",
                "Antigravity printed no valid Google sign-in link",
            ));
        };
        let pending = PendingSignIn {
            attempt_id,
            provider_id: "antigravity".to_owned(),
            reconnect_account_id,
            step: SignInStep::OAuthLink {
                auth_url,
                instructions: "Open the link, sign in to Google, then paste the code or callback URL."
                    .to_owned(),
                placeholder: "Paste authorization code or callback URL".to_owned(),
            },
        };
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(pending.clone());
        *guard = Some(ActiveLogin {
            pending: pending.clone(),
            state,
            scratch_dir,
            child,
            stdin: Some(stdin),
        });
        Ok(pending)
    }

    pub async fn finish_login(
        &self,
        req: &SignInFinishReq,
        data_dir: &Path,
    ) -> Result<(String, Option<String>, String), HostError> {
        let mut guard = self.active.lock().await;
        let Some(active) = guard.as_mut() else {
            return Err(HostError::new("no_attempt", "no Antigravity sign-in is waiting"));
        };
        if active.pending.attempt_id != req.attempt_id {
            return Err(HostError::new("no_attempt", "sign-in attempt id does not match"));
        }
        let Some(line) = validate_paste(&active.state, &req.input) else {
            return Err(HostError::new(
                "invalid_paste",
                "that is not the code or callback URL for this sign-in",
            ));
        };
        let mut active = guard
            .take()
            .ok_or_else(|| HostError::new("no_attempt", "no Antigravity sign-in is waiting"))?;
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        complete_login(&mut active, &line, data_dir, req.label.clone()).await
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
    active: &mut ActiveLogin,
    line: &str,
    data_dir: &Path,
    label: Option<String>,
) -> Result<(String, Option<String>, String), HostError> {
    if let Some(mut stdin) = active.stdin.take() {
        let _ = stdin.write_all(format!("{line}\n").as_bytes()).await;
        let _ = stdin.flush().await;
    }
    let status = tokio::time::timeout(FINISH_TIMEOUT, active.child.wait()).await;
    let ok = matches!(status, Ok(Ok(s)) if s.success());
    if !ok {
        let _ = active.child.kill().await;
        let _ = fs::remove_dir_all(&active.scratch_dir);
        return Err(HostError::new(
            "signin_failed",
            "Antigravity sign-in did not complete successfully",
        ));
    }
    let account_id = match active.pending.reconnect_account_id.clone() {
        Some(existing) if !existing.trim().is_empty() => existing,
        _ => format!("agy_{}", random_hex(6)?),
    };
    let src = active.scratch_dir.join(APP_DATA_DIR).join(TOKEN_FILE);
    let dst_dir = data_dir
        .join("antigravity")
        .join("accounts")
        .join(&account_id)
        .join(APP_DATA_DIR);
    let copied = copy_opaque_token(&src, &dst_dir);
    let _ = fs::remove_dir_all(&active.scratch_dir);
    let token_path = copied?;
    let identity = read_token_email(&token_path);
    Ok((account_id, label, identity))
}

pub fn read_token_email(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    extract_token_email(&bytes).unwrap_or_default()
}

fn extract_token_email(bytes: &[u8]) -> Option<String> {
    let parsed: Value = serde_json::from_slice(bytes).ok()?;
    if let Some(email) = non_empty_str(parsed.get("email")) {
        return Some(email);
    }
    let id_token = parsed.get("id_token")?.as_str()?;
    jwt_payload_email(id_token)
}

fn jwt_payload_email(token: &str) -> Option<String> {
    let payload_b64 = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .ok()?;
    let payload: Value = serde_json::from_slice(&decoded).ok()?;
    non_empty_str(payload.get("email"))
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn spawn_login(
    binary: &Path,
    scratch: &Path,
    cwd: &Path,
    tmp: &Path,
) -> Result<(Child, ChildStdin, tokio::process::ChildStdout), HostError> {
    let base: Vec<(String, String)> = std::env::vars().collect();
    let env = build_clean_env(&base, scratch, tmp, true);
    let mut cmd = Command::new(binary);
    cmd.args(acp_args(scratch, &["--login"]))
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|err| HostError::new("agy_spawn", err.to_string()))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| HostError::new("agy_spawn", "missing login stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HostError::new("agy_spawn", "missing login stdout"))?;
    Ok((child, stdin, stdout))
}

async fn read_auth_url(stdout: tokio::process::ChildStdout) -> Result<String, HostError> {
    let mut lines = BufReader::new(stdout).lines();
    let read = async {
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.starts_with("https://accounts.google.com/") {
                return Ok(trimmed.to_owned());
            }
        }
        Err(HostError::new(
            "invalid_auth_url",
            "Antigravity exited before printing a sign-in link",
        ))
    };
    tokio::time::timeout(FIND_LINK_TIMEOUT, read)
        .await
        .map_err(|_| HostError::new("signin_timeout", "timed out waiting for sign-in link"))?
}

async fn cleanup_login(mut active: ActiveLogin) {
    let _ = active.child.kill().await;
    let _ = fs::remove_dir_all(&active.scratch_dir);
}

pub fn validate_auth_url(raw: &str) -> Option<String> {
    if raw.len() > MAX_URL_LEN
        || raw.chars().any(char::is_whitespace)
        || raw.contains('#')
        || !raw.starts_with(AUTH_URL_PREFIX)
    {
        return None;
    }
    let query = &raw[AUTH_URL_PREFIX.len()..];
    let state = single_param(query, "state")?;
    let response_type = single_param(query, "response_type")?;
    let redirect = single_param(query, "redirect_uri")?;
    if response_type != "code"
        || state.is_empty()
        || state.len() > MAX_STATE_LEN
        || state.chars().any(char::is_whitespace)
        || redirect != REDIRECT_URI
    {
        return None;
    }
    Some(state)
}

pub fn validate_paste(expected_state: &str, raw: &str) -> Option<String> {
    let value = raw.trim();
    if is_bare_code(value) {
        return Some(value.to_owned());
    }
    if value.len() > MAX_URL_LEN
        || value.chars().any(char::is_whitespace)
        || !value.starts_with(CALLBACK_PREFIX)
    {
        return None;
    }
    let without_frag = value.split('#').next().unwrap_or(value);
    let query = &without_frag[CALLBACK_PREFIX.len()..];
    let state = single_param(query, "state")?;
    let code = single_param(query, "code")?;
    if state != expected_state || code.is_empty() {
        return None;
    }
    Some(value.to_owned())
}

fn is_bare_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CODE_LEN
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'~' | b'-')
        })
}

fn single_param(query: &str, name: &str) -> Option<String> {
    let mut found = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(k)? == name {
            if found.is_some() {
                return None;
            }
            found = Some(percent_decode(v)?);
        }
    }
    found
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
                let val = u8::from_str_radix(hex, 16).ok()?;
                out.push(val);
                i += 3;
            }
            b'%' => return None,
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

pub fn copy_opaque_token(src: &Path, dst_dir: &Path) -> Result<PathBuf, HostError> {
    let meta = fs::symlink_metadata(src)
        .map_err(|_| HostError::new("missing_token", "no token file to copy"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(HostError::new("invalid_token", "token path must be a regular file"));
    }
    if meta.len() == 0 || meta.len() > MAX_TOKEN_BYTES {
        return Err(HostError::new("invalid_token", "token file is empty or exceeds 1 MiB"));
    }
    let bytes = fs::read(src).map_err(|err| HostError::new("token_read", err.to_string()))?;
    create_private_dir(dst_dir)?;
    let tmp_path = dst_dir.join(format!(".copy-{}", random_hex(6)?));
    write_private_file(&tmp_path, &bytes)?;
    let final_path = dst_dir.join(TOKEN_FILE);
    fs::rename(&tmp_path, &final_path)
        .map_err(|err| HostError::new("token_rename", err.to_string()))?;
    Ok(final_path)
}

fn validate_reconnect_id(reconnect_account_id: Option<&str>) -> Result<(), HostError> {
    let Some(id) = reconnect_account_id else {
        return Ok(());
    };
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err(HostError::new(
            "invalid_account_id",
            "reconnect_account_id must be non-empty ASCII alphanumeric, '_' or '-'",
        ));
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), HostError> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|err| HostError::new("token_write", err.to_string()))?;
    file.write_all(bytes)
        .map_err(|err| HostError::new("token_write", err.to_string()))
}

fn create_private_dir(path: &Path) -> Result<(), HostError> {
    fs::create_dir_all(path).map_err(|err| HostError::new("fs_error", err.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}
