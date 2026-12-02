use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use dyna_accounts_contracts::{PendingSignIn, SignInFinishReq, SignInStep};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

use crate::host::{HostError, random_hex};
use crate::vibe::config::{build_clean_env, ensure_private_dir};

const AUTH_METHOD: &str = "browser-auth-delegated";
const SIGNIN_URL_PREFIX: &str = "https://console.mistral.ai/";
const MAX_URL_LEN: usize = 16_384;
const MAX_ACCOUNT_ID_LEN: usize = 64;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETE_TIMEOUT: Duration = Duration::from_secs(300);

struct ActiveVibeLogin {
    pending: PendingSignIn,
    account_id: String,
    account_dir: PathBuf,
    child: Child,
    complete_rx: oneshot::Receiver<Result<(), HostError>>,
    complete_task: JoinHandle<()>,
}

#[derive(Default)]
pub struct VibeLoginManager {
    active: AsyncMutex<Option<ActiveVibeLogin>>,
    snapshot: Mutex<Option<PendingSignIn>>,
}

impl VibeLoginManager {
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
        let valid_reconnect = validate_reconnect_id(reconnect_account_id.as_deref())?;
        let mut guard = self.active.lock().await;
        if let Some(prev) = guard.take() {
            cleanup_login(prev).await;
        }
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let account_id = match valid_reconnect.clone() {
            Some(existing) => existing,
            None => format!("vibe_{}", random_hex(6)?),
        };
        let (acct_dir, tmp_dir) = prepare_account_dirs(data_dir, &account_id)?;
        let (mut child, mut stdin, stdout) = spawn_vibe_login(binary, &acct_dir, &tmp_dir)?;
        let mut lines = BufReader::new(stdout).lines();
        let (attempt_id, auth_url) = match run_start_handshake(&mut stdin, &mut lines).await {
            Ok(pair) => pair,
            Err(err) => {
                let _ = child.kill().await;
                return Err(err);
            }
        };
        let (tx, rx) = oneshot::channel();
        let complete_attempt = attempt_id.clone();
        let complete_task = tokio::spawn(async move {
            let _ = tx.send(run_complete_rpc(&mut stdin, &mut lines, &complete_attempt).await);
        });
        let pending = PendingSignIn {
            attempt_id,
            provider_id: "mistral-vibe".to_owned(),
            reconnect_account_id: valid_reconnect,
            step: SignInStep::BrowserPoll {
                auth_url,
                instructions: "Open the link and sign in to Mistral Vibe in your browser."
                    .to_owned(),
            },
        };
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(pending.clone());
        *guard = Some(ActiveVibeLogin {
            pending: pending.clone(),
            account_id,
            account_dir: acct_dir,
            child,
            complete_rx: rx,
            complete_task,
        });
        Ok(pending)
    }

    pub async fn finish_login(
        &self,
        req: &SignInFinishReq,
    ) -> Result<(String, Option<String>, String), HostError> {
        let mut guard = self.active.lock().await;
        let matches = guard
            .as_ref()
            .is_some_and(|a| a.pending.attempt_id == req.attempt_id);
        if !matches {
            return Err(HostError::new(
                "no_attempt",
                "no Mistral Vibe sign-in attempt matches that id",
            ));
        }
        let mut active = guard
            .take()
            .ok_or_else(|| HostError::new("no_attempt", "no Mistral Vibe sign-in is waiting"))?;
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        drop(guard);
        let result = tokio::time::timeout(COMPLETE_TIMEOUT, &mut active.complete_rx).await;
        let _ = active.child.kill().await;
        match result {
            Ok(Ok(Ok(()))) => {
                let identity = read_whoami_email(&active.account_dir);
                Ok((active.account_id, req.label.clone(), identity))
            }
            Ok(Ok(Err(err))) => Err(err),
            _ => Err(HostError::new(
                "signin_failed",
                "Mistral Vibe browser sign-in did not complete",
            )),
        }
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

async fn cleanup_login(mut active: ActiveVibeLogin) {
    active.complete_task.abort();
    let _ = active.child.kill().await;
}

pub fn read_whoami_email(account_dir: &Path) -> String {
    let Ok(bytes) = std::fs::read(account_dir.join("whoami_cache.json")) else {
        return String::new();
    };
    let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
        return String::new();
    };
    non_empty_str(parsed.get("email"))
        .or_else(|| non_empty_str(parsed.get("account").and_then(|a| a.get("email"))))
        .unwrap_or_default()
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn prepare_account_dirs(
    data_dir: &Path,
    account_id: &str,
) -> Result<(std::path::PathBuf, std::path::PathBuf), HostError> {
    let acct_dir = data_dir
        .join("mistral-vibe")
        .join("accounts")
        .join(account_id);
    let tmp_dir = acct_dir.join("tmp");
    ensure_private_dir(&acct_dir)?;
    ensure_private_dir(&tmp_dir)?;
    Ok((acct_dir, tmp_dir))
}

fn spawn_vibe_login(
    binary: &Path,
    account_dir: &Path,
    tmp_dir: &Path,
) -> Result<(Child, ChildStdin, ChildStdout), HostError> {
    let base: Vec<(String, String)> = std::env::vars().collect();
    let env = build_clean_env(&base, account_dir, tmp_dir);
    let mut cmd = Command::new(binary);
    cmd.current_dir(account_dir)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|err| HostError::new("vibe_spawn", err.to_string()))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| HostError::new("vibe_spawn", "missing login stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HostError::new("vibe_spawn", "missing login stdout"))?;
    Ok((child, stdin, stdout))
}

async fn run_start_handshake(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
) -> Result<(String, String), HostError> {
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "_meta": { "browser-auth-delegated": true }
            },
            "clientInfo": { "name": "dyna-agent-cli", "version": "0.1.0" },
        },
    });
    let _ = rpc_exchange(stdin, lines, 1, &init_req, RPC_TIMEOUT).await?;
    let start_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "authenticate",
        "params": {
            "methodId": AUTH_METHOD,
            "_meta": { "action": "start" },
        },
    });
    let res = rpc_exchange(stdin, lines, 2, &start_req, RPC_TIMEOUT).await?;
    let meta = res
        .get("_meta")
        .and_then(|m| m.get(AUTH_METHOD))
        .unwrap_or(&res);
    let attempt_id = meta
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| HostError::new("signin_failed", "vibe-acp start missing attemptId"))?
        .to_owned();
    let raw_url = meta
        .get("signInUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| HostError::new("signin_failed", "vibe-acp start missing signInUrl"))?;
    let auth_url = validate_signin_url(raw_url)?;
    Ok((attempt_id, auth_url))
}

async fn run_complete_rpc(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    attempt_id: &str,
) -> Result<(), HostError> {
    let complete_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "authenticate",
        "params": {
            "methodId": AUTH_METHOD,
            "_meta": { "action": "complete", "attemptId": attempt_id },
        },
    });
    let res = rpc_exchange(stdin, lines, 3, &complete_req, COMPLETE_TIMEOUT).await?;
    validate_complete_response(&res)
}

pub(crate) fn validate_complete_response(res: &Value) -> Result<(), HostError> {
    let Some(meta) = res.get("_meta").and_then(|m| m.get(AUTH_METHOD)) else {
        return Err(HostError::new(
            "signin_failed",
            "vibe-acp complete response missing _meta.browser-auth-delegated",
        ));
    };
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if status != "completed" {
        return Err(HostError::new(
            "signin_failed",
            format!("vibe-acp sign-in did not complete (status: {status})"),
        ));
    }
    let persist = meta
        .get("persistResult")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if persist != "completed" {
        return Err(HostError::new(
            "signin_failed",
            format!("vibe-acp sign-in did not persist credentials (persistResult: {persist})"),
        ));
    }
    Ok(())
}

async fn rpc_exchange(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    expected_id: u64,
    request: &Value,
    timeout: Duration,
) -> Result<Value, HostError> {
    let mut bytes = serde_json::to_vec(request)
        .map_err(|err| HostError::new("vibe_encode", err.to_string()))?;
    bytes.push(b'\n');
    stdin
        .write_all(&bytes)
        .await
        .map_err(|err| HostError::new("vibe_write", err.to_string()))?;
    stdin
        .flush()
        .await
        .map_err(|err| HostError::new("vibe_write", err.to_string()))?;
    let read_fut = async {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) != Some(expected_id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("vibe-acp authentication error");
                return Err(HostError::new("signin_failed", message));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
        Err(HostError::new(
            "vibe_closed",
            "vibe-acp closed stdout during sign-in",
        ))
    };
    tokio::time::timeout(timeout, read_fut)
        .await
        .map_err(|_| HostError::new("signin_timeout", "timed out waiting for vibe-acp"))?
}

pub fn validate_reconnect_id(raw: Option<&str>) -> Result<Option<String>, HostError> {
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

pub fn validate_signin_url(raw: &str) -> Result<String, HostError> {
    let trimmed = raw.trim();
    let authority = trimmed
        .strip_prefix("https://")
        .and_then(|s| s.split('/').next())
        .unwrap_or_default();
    if trimmed.len() > MAX_URL_LEN
        || !trimmed.starts_with(SIGNIN_URL_PREFIX)
        || trimmed.chars().any(char::is_whitespace)
        || authority.contains('@')
    {
        return Err(HostError::new(
            "invalid_auth_url",
            "vibe-acp returned a sign-in URL outside console.mistral.ai",
        ));
    }
    Ok(trimmed.to_owned())
}
