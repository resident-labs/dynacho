use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use dyna_machines_contracts::{ExecShellRes, ExecStatus, MachineProbe, MachineRecord, SshProfile};
use tempfile::{Builder, NamedTempFile};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{Semaphore, watch};

use crate::probe_parse::{PROBE_COMMAND, parse_probe_output, unreachable_probe};

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_DIALS: usize = 4;
const DEFAULT_EXEC_TIMEOUT_MS: u64 = 30_000;
const MIN_EXEC_TIMEOUT_MS: u64 = 1_000;
const MAX_EXEC_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_EXEC_MAX_OUTPUT_BYTES: usize = 32_768;
const MIN_EXEC_MAX_OUTPUT_BYTES: usize = 1;
const MAX_EXEC_MAX_OUTPUT_BYTES: usize = 65_536;

pub(crate) struct ExecParams<'a> {
    pub command: &'a str,
    pub cwd: Option<&'a str>,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct SshBinaries {
    pub ssh: String,
}

impl Default for SshBinaries {
    fn default() -> Self {
        Self {
            ssh: "ssh".to_owned(),
        }
    }
}

pub(crate) struct SshTransport {
    binaries: SshBinaries,
    dial_semaphore: Arc<Semaphore>,
}

impl SshTransport {
    pub(crate) fn new(binaries: SshBinaries) -> Self {
        Self {
            binaries,
            dial_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DIALS)),
        }
    }

    pub(crate) async fn probe_machine(
        &self,
        record: &MachineRecord,
        checked_at_ms: i64,
        mut unmount_rx: watch::Receiver<bool>,
    ) -> Option<MachineProbe> {
        let spawn_check = unmount_rx.clone();
        tokio::select! {
            biased;
            _ = wait_unmount(&mut unmount_rx) => None,
            res = tokio::time::timeout(PROBE_TIMEOUT, self.run_probe(record, checked_at_ms, spawn_check)) => {
                match res {
                    Ok(Some(probe)) => Some(probe),
                    Ok(None) => None,
                    Err(_) => Some(unreachable_probe(checked_at_ms, "probe timed out after 15s")),
                }
            }
        }
    }

    async fn run_probe(
        &self,
        record: &MachineRecord,
        checked_at_ms: i64,
        cancel_rx: watch::Receiver<bool>,
    ) -> Option<MachineProbe> {
        let Ok(_permit) = self.dial_semaphore.acquire().await else {
            return Some(unreachable_probe(checked_at_ms, "dial semaphore closed"));
        };
        if *cancel_rx.borrow() {
            return None;
        }
        let pinned_file = match write_pinned_known_hosts(&record.exec_ssh) {
            Ok(file) => file,
            Err(err) => return Some(unreachable_probe(checked_at_ms, err)),
        };
        let known_hosts_path = match validate_known_hosts_option_path(pinned_file.path()) {
            Ok(path) => path,
            Err(err) => return Some(unreachable_probe(checked_at_ms, err)),
        };
        let args = build_probe_args(&record.exec_ssh, Path::new(&known_hosts_path));
        if *cancel_rx.borrow() {
            return None;
        }
        Some(match run_captured(&self.binaries.ssh, &args, MAX_OUTPUT_BYTES).await {
            Ok((0, stdout, _, _)) => parse_probe_output(&stdout, checked_at_ms),
            Ok((code, _, stderr, _)) => {
                let detail = format_ssh_error(code, &stderr);
                unreachable_probe(checked_at_ms, detail)
            }
            Err(err) => unreachable_probe(checked_at_ms, err),
        })
    }

    pub(crate) async fn exec_shell(
        &self,
        record: &MachineRecord,
        params: &ExecParams<'_>,
        mut unmount_rx: watch::Receiver<bool>,
    ) -> ExecShellRes {
        let timeout_ms = params
            .timeout_ms
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
            .clamp(MIN_EXEC_TIMEOUT_MS, MAX_EXEC_TIMEOUT_MS);
        let max_output_bytes = params
            .max_output_bytes
            .unwrap_or(DEFAULT_EXEC_MAX_OUTPUT_BYTES)
            .clamp(MIN_EXEC_MAX_OUTPUT_BYTES, MAX_EXEC_MAX_OUTPUT_BYTES);
        let remote_command = build_remote_command(params.command, params.cwd);
        let cancel_rx = unmount_rx.clone();
        tokio::select! {
            biased;
            _ = wait_unmount(&mut unmount_rx) => {
                interrupted_exec("machine plugin unmounted while command was running")
            }
            res = tokio::time::timeout(
                Duration::from_millis(timeout_ms),
                self.run_exec(record, &remote_command, max_output_bytes, cancel_rx),
            ) => match res {
                Ok(exec_res) => exec_res,
                Err(_) => interrupted_exec(format!("command timed out after {timeout_ms}ms")),
            }
        }
    }

    async fn run_exec(
        &self,
        record: &MachineRecord,
        remote_command: &str,
        max_output_bytes: usize,
        cancel_rx: watch::Receiver<bool>,
    ) -> ExecShellRes {
        let Ok(_permit) = self.dial_semaphore.acquire().await else {
            return interrupted_exec("dial semaphore closed");
        };
        if *cancel_rx.borrow() {
            return interrupted_exec("machine plugin unmounted before command started");
        }
        let pinned_file = match write_pinned_known_hosts(&record.exec_ssh) {
            Ok(file) => file,
            Err(err) => return interrupted_exec(err),
        };
        let known_hosts_path = match validate_known_hosts_option_path(pinned_file.path()) {
            Ok(path) => path,
            Err(err) => return interrupted_exec(err),
        };
        let args = build_ssh_args(&record.exec_ssh, Path::new(&known_hosts_path), remote_command);
        if *cancel_rx.borrow() {
            return interrupted_exec("machine plugin unmounted before command started");
        }
        map_exec_outcome(run_captured(&self.binaries.ssh, &args, max_output_bytes).await)
    }
}

fn interrupted_exec(stderr: impl Into<String>) -> ExecShellRes {
    ExecShellRes {
        ok: false,
        exit_code: None,
        stdout: String::new(),
        stderr: stderr.into(),
        truncated: false,
        status: ExecStatus::UnknownInterrupted,
    }
}

fn map_exec_outcome(outcome: Result<(i32, String, String, bool), String>) -> ExecShellRes {
    match outcome {
        Ok((0, stdout, stderr, truncated)) => ExecShellRes {
            ok: true,
            exit_code: Some(0),
            stdout,
            stderr,
            truncated,
            status: ExecStatus::Done,
        },
        Ok((code, stdout, stderr, truncated)) if code == 255 || code < 0 => ExecShellRes {
            ok: false,
            exit_code: None,
            stdout,
            stderr,
            truncated,
            status: ExecStatus::UnknownInterrupted,
        },
        Ok((code, stdout, stderr, truncated)) => ExecShellRes {
            ok: false,
            exit_code: Some(code),
            stdout,
            stderr,
            truncated,
            status: ExecStatus::Failed,
        },
        Err(err) => interrupted_exec(err),
    }
}

pub(crate) fn posix_single_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

pub(crate) fn build_remote_command(command: &str, cwd: Option<&str>) -> String {
    match cwd {
        Some(dir) => format!("cd {} && {command}", posix_single_quote(dir)),
        None => command.to_owned(),
    }
}

async fn wait_unmount(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

pub(crate) fn build_probe_args(profile: &SshProfile, known_hosts_path: &Path) -> Vec<String> {
    build_ssh_args(profile, known_hosts_path, PROBE_COMMAND)
}

pub(crate) fn build_ssh_args(
    profile: &SshProfile,
    known_hosts_path: &Path,
    remote_command: &str,
) -> Vec<String> {
    vec![
        "-F".to_owned(),
        "/dev/null".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=10".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=yes".to_owned(),
        "-o".to_owned(),
        format!("UserKnownHostsFile={}", known_hosts_path.display()),
        "-o".to_owned(),
        "GlobalKnownHostsFile=/dev/null".to_owned(),
        "-o".to_owned(),
        "VerifyHostKeyDNS=no".to_owned(),
        "-o".to_owned(),
        "IdentitiesOnly=yes".to_owned(),
        "-o".to_owned(),
        "ForwardAgent=no".to_owned(),
        "-o".to_owned(),
        "ClearAllForwardings=yes".to_owned(),
        "-i".to_owned(),
        profile.identity_file.clone(),
        "-p".to_owned(),
        profile.port.to_string(),
        "--".to_owned(),
        format!("{}@{}", profile.user, profile.destination),
        remote_command.to_owned(),
    ]
}

pub(crate) fn validate_known_hosts_option_path(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| "known_hosts temp path is not valid UTF-8".to_owned())?;
    if text.is_empty()
        || text
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '%' | '\\') || c.is_control())
    {
        return Err(
            "known_hosts temp path contains unsafe OpenSSH option characters".to_owned(),
        );
    }
    Ok(text.to_owned())
}

fn known_hosts_spec(destination: &str, port: u16) -> String {
    if port == 22 {
        destination.to_owned()
    } else {
        format!("[{destination}]:{port}")
    }
}

fn write_pinned_known_hosts(profile: &SshProfile) -> Result<NamedTempFile, String> {
    let mut builder = Builder::new();
    builder.prefix("dm-kh-");
    #[cfg(unix)]
    let file_res = builder.tempfile_in("/tmp");
    #[cfg(not(unix))]
    let file_res = builder.tempfile();
    let mut file = file_res.map_err(|err| format!("known_hosts tempfile error: {err}"))?;
    let host_spec = known_hosts_spec(&profile.destination, profile.port);
    writeln!(file, "{host_spec} {}", profile.host_key)
        .map_err(|err| format!("known_hosts write error: {err}"))?;
    file.flush()
        .map_err(|err| format!("known_hosts flush error: {err}"))?;
    Ok(file)
}

async fn run_captured(
    program: &str,
    args: &[String],
    max_output_bytes: usize,
) -> Result<(i32, String, String, bool), String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {program}: {err}"))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let ((stdout, stdout_trunc), (stderr, stderr_trunc), status) = tokio::join!(
        read_bounded(stdout_pipe, max_output_bytes),
        read_bounded(stderr_pipe, max_output_bytes),
        child.wait()
    );
    let code = status
        .map_err(|err| format!("failed to wait on {program}: {err}"))?
        .code()
        .unwrap_or(-1);
    Ok((code, stdout, stderr, stdout_trunc || stderr_trunc))
}

async fn read_bounded<R: AsyncRead + Unpin>(pipe: Option<R>, max_bytes: usize) -> (String, bool) {
    let Some(mut reader) = pipe else {
        return (String::new(), false);
    };
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < max_bytes {
                    let take = (max_bytes - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

fn format_ssh_error(code: i32, stderr: &str) -> String {
    if stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || stderr.contains("Host key verification failed")
    {
        return "Host key does not match the enrolled key".to_owned();
    }
    let last = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("");
    if last.is_empty() {
        format!("ssh exited with status {code}")
    } else {
        truncate_detail(&format!("ssh exited ({code}): {last}"))
    }
}

fn truncate_detail(text: &str) -> String {
    const LIMIT: usize = 200;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(LIMIT - 1).collect();
    out.push('…');
    out
}
