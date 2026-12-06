use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_machines_contracts::{MachineProbe, MachineRecord, SshProfile};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::probe_parse::{PROBE_COMMAND, parse_probe_output, unreachable_probe};

pub(crate) const ROLE_EXEC: &str = "exec_ssh";
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const RETIRE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_DIALS: usize = 4;

#[derive(Debug, Clone)]
pub struct SshBinaries {
    pub ssh: String,
    pub ssh_keygen: String,
}

impl Default for SshBinaries {
    fn default() -> Self {
        Self {
            ssh: "ssh".to_owned(),
            ssh_keygen: "ssh-keygen".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveMaster {
    control_path: PathBuf,
    profile: SshProfile,
}

pub(crate) struct SshTransport {
    socket_dir: PathBuf,
    binaries: SshBinaries,
    dial_semaphore: Arc<Semaphore>,
    active_masters: Mutex<HashMap<String, Vec<ActiveMaster>>>,
}

impl SshTransport {
    pub(crate) fn new(socket_dir: PathBuf, binaries: SshBinaries) -> Self {
        Self {
            socket_dir,
            binaries,
            dial_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DIALS)),
            active_masters: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn control_path(
        &self,
        enrollment_id: &str,
        role: &str,
        profile: &SshProfile,
    ) -> PathBuf {
        let digest = profile_trust_hash(enrollment_id, role, profile);
        let short = &digest[..16];
        self.socket_dir.join(format!("cm-{short}.sock"))
    }

    pub(crate) async fn probe_machine(
        &self,
        record: &MachineRecord,
        checked_at_ms: i64,
    ) -> MachineProbe {
        match tokio::time::timeout(PROBE_TIMEOUT, self.run_probe(record, checked_at_ms)).await {
            Ok(probe) => probe,
            Err(_) => unreachable_probe(checked_at_ms, "probe timed out after 15s"),
        }
    }

    async fn run_probe(&self, record: &MachineRecord, checked_at_ms: i64) -> MachineProbe {
        let Ok(_permit) = self.dial_semaphore.acquire().await else {
            return unreachable_probe(checked_at_ms, "dial semaphore closed");
        };
        if let Err(err) = ensure_socket_dir(&self.socket_dir) {
            return unreachable_probe(checked_at_ms, err);
        }
        if let Err(err) = self.verify_host_key(&record.exec_ssh).await {
            return unreachable_probe(checked_at_ms, err);
        }
        let control_path = self.control_path(&record.enrollment_id, ROLE_EXEC, &record.exec_ssh);
        self.track_master(&record.enrollment_id, &control_path, &record.exec_ssh);
        let args = build_probe_args(&record.exec_ssh, &control_path);
        match run_captured(&self.binaries.ssh, &args, None).await {
            Ok((0, stdout, _)) => parse_probe_output(&stdout, checked_at_ms),
            Ok((code, _, stderr)) => {
                let detail = format_ssh_error(code, &stderr);
                unreachable_probe(checked_at_ms, detail)
            }
            Err(err) => unreachable_probe(checked_at_ms, err),
        }
    }

    pub(crate) async fn verify_host_key(&self, profile: &SshProfile) -> Result<(), String> {
        let host_spec = known_hosts_spec(&profile.destination, profile.port);
        let find_args = vec![
            "-F".to_owned(),
            host_spec,
            "-f".to_owned(),
            profile.known_hosts_file.clone(),
        ];
        let (code, stdout, stderr) =
            run_captured(&self.binaries.ssh_keygen, &find_args, None).await?;
        if code != 0 {
            return Err(format_keygen_error("known_hosts lookup failed", &stderr));
        }
        let mut key_lines: String = stdout
            .lines()
            .filter(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !trimmed.starts_with('#')
            })
            .collect::<Vec<_>>()
            .join("\n");
        if key_lines.is_empty() {
            return Err("no matching host key entry in known_hosts".to_owned());
        }
        key_lines.push('\n');
        let fp_args = vec![
            "-l".to_owned(),
            "-E".to_owned(),
            "sha256".to_owned(),
            "-f".to_owned(),
            "-".to_owned(),
        ];
        let (fp_code, fp_stdout, fp_stderr) =
            run_captured(&self.binaries.ssh_keygen, &fp_args, Some(key_lines.as_bytes())).await?;
        if fp_code != 0 {
            return Err(format_keygen_error("fingerprint check failed", &fp_stderr));
        }
        let matched = fp_stdout
            .lines()
            .filter_map(|line| line.split_whitespace().nth(1))
            .any(|token| token == profile.host_key_fingerprint);
        if !matched {
            return Err("pinned host key fingerprint mismatch".to_owned());
        }
        Ok(())
    }

    pub(crate) async fn retire_machine(&self, enrollment_id: &str) {
        let masters = self
            .active_masters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(enrollment_id)
            .unwrap_or_default();
        for master in masters {
            self.exit_master(&master).await;
        }
    }

    pub(crate) async fn retire_all(&self) {
        let all: Vec<ActiveMaster> = self
            .active_masters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .flat_map(|(_, list)| list)
            .collect();
        for master in all {
            self.exit_master(&master).await;
        }
    }

    async fn exit_master(&self, master: &ActiveMaster) {
        let args = build_retire_args(&master.profile, &master.control_path);
        let _ = tokio::time::timeout(
            RETIRE_TIMEOUT,
            run_captured(&self.binaries.ssh, &args, None),
        )
        .await;
        let _ = tokio::fs::remove_file(&master.control_path).await;
    }

    fn track_master(&self, enrollment_id: &str, control_path: &Path, profile: &SshProfile) {
        let mut map = self.active_masters.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.entry(enrollment_id.to_owned()).or_default();
        if !list.iter().any(|m| m.control_path == control_path) {
            list.push(ActiveMaster {
                control_path: control_path.to_path_buf(),
                profile: profile.clone(),
            });
        }
    }
}

pub(crate) fn profile_trust_hash(
    enrollment_id: &str,
    role: &str,
    profile: &SshProfile,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        enrollment_id,
        role,
        profile.destination.as_str(),
        &profile.port.to_string(),
        profile.user.as_str(),
        profile.identity_file.as_str(),
        profile.known_hosts_file.as_str(),
        profile.host_key_fingerprint.as_str(),
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

pub(crate) fn build_probe_args(profile: &SshProfile, control_path: &Path) -> Vec<String> {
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
        format!("UserKnownHostsFile={}", profile.known_hosts_file),
        "-o".to_owned(),
        "IdentitiesOnly=yes".to_owned(),
        "-o".to_owned(),
        "ForwardAgent=no".to_owned(),
        "-o".to_owned(),
        "ClearAllForwardings=yes".to_owned(),
        "-o".to_owned(),
        "ControlMaster=auto".to_owned(),
        "-o".to_owned(),
        "ControlPersist=60s".to_owned(),
        "-o".to_owned(),
        format!("ControlPath={}", control_path.display()),
        "-i".to_owned(),
        profile.identity_file.clone(),
        "-p".to_owned(),
        profile.port.to_string(),
        "--".to_owned(),
        format!("{}@{}", profile.user, profile.destination),
        PROBE_COMMAND.to_owned(),
    ]
}

fn build_retire_args(profile: &SshProfile, control_path: &Path) -> Vec<String> {
    vec![
        "-F".to_owned(),
        "/dev/null".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        format!("ControlPath={}", control_path.display()),
        "-O".to_owned(),
        "exit".to_owned(),
        "--".to_owned(),
        format!("{}@{}", profile.user, profile.destination),
    ]
}

fn known_hosts_spec(destination: &str, port: u16) -> String {
    if port == 22 {
        destination.to_owned()
    } else {
        format!("[{destination}]:{port}")
    }
}

fn ensure_socket_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("socket dir error: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("socket dir permissions error: {err}"))?;
    }
    Ok(())
}

async fn run_captured(
    program: &str,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
) -> Result<(i32, String, String), String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn {program}: {err}"))?;
    if let Some(input) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(input).await;
        let _ = stdin.shutdown().await;
    }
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
    let first = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        format!("ssh exited with status {code}")
    } else {
        truncate_detail(&format!("ssh exited ({code}): {first}"))
    }
}

fn format_keygen_error(prefix: &str, stderr: &str) -> String {
    let first = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        prefix.to_owned()
    } else {
        truncate_detail(&format!("{prefix}: {first}"))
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
