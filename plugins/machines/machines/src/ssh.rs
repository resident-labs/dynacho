use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use dyna_machines_contracts::{MachineProbe, MachineRecord, SshProfile};
use tempfile::{Builder, NamedTempFile};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{Semaphore, watch};

use crate::probe_parse::{PROBE_COMMAND, parse_probe_output, unreachable_probe};

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_DIALS: usize = 4;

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
        Some(match run_captured(&self.binaries.ssh, &args).await {
            Ok((0, stdout, _)) => parse_probe_output(&stdout, checked_at_ms),
            Ok((code, _, stderr)) => {
                let detail = format_ssh_error(code, &stderr);
                unreachable_probe(checked_at_ms, detail)
            }
            Err(err) => unreachable_probe(checked_at_ms, err),
        })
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
        PROBE_COMMAND.to_owned(),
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

async fn run_captured(program: &str, args: &[String]) -> Result<(i32, String, String), String> {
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
    let (stdout, stderr, status) = tokio::join!(
        read_bounded(stdout_pipe),
        read_bounded(stderr_pipe),
        child.wait()
    );
    let code = status
        .map_err(|err| format!("failed to wait on {program}: {err}"))?
        .code()
        .unwrap_or(-1);
    Ok((code, stdout, stderr))
}

async fn read_bounded<R: AsyncRead + Unpin>(pipe: Option<R>) -> String {
    let Some(mut reader) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    while buf.len() < MAX_OUTPUT_BYTES {
        let remaining = MAX_OUTPUT_BYTES - buf.len();
        let limit = remaining.min(chunk.len());
        match reader.read(&mut chunk[..limit]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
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
