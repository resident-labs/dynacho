use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, call_json};
use crate::manifest::{COMPUTE_HOSTS_SERVICE, READ_CAP};

#[derive(Clone, Copy)]
pub(crate) enum Place<'a> {
    Local(&'a str),
    Remote(&'a str),
}

pub(crate) struct RemoteStart<'a> {
    pub host_id: &'a str,
    pub id: &'a str,
    pub script: &'a str,
    pub timeout_secs: u64,
    pub use_systemd: bool,
}

#[derive(Deserialize)]
struct ShellOut {
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    exit_code: i32,
}

pub(crate) struct Started {
    pub dir: String,
    pub pgid: i64,
}

pub(crate) struct ExitInfo {
    pub code: i32,
    pub ended_ms: Option<i64>,
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub(crate) fn start_command(id: &str, script: &str) -> String {
    let encoded = STANDARD.encode(script);
    format!(
        "d=\"${{TMPDIR:-/tmp}}/dyna-jobs/{id}\"; export d; mkdir -p \"$d\" \
         && printf %s {encoded} | base64 -d >\"$d/cmd.sh\" \
         && {{ ( setsid -w sh -c 'echo $$ >\"$d/pid\"; exec bash \"$d/cmd.sh\"' >\"$d/out\" 2>&1 </dev/null; \
         rc=$?; printf '%s %s\\n' \"$rc\" \"$(date +%s)\" >\"$d/exit.tmp\"; mv \"$d/exit.tmp\" \"$d/exit\" ) </dev/null >/dev/null 2>&1 & }}; \
         i=0; while [ ! -s \"$d/pid\" ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
         echo \"$d\"; cat \"$d/pid\""
    )
}

pub(crate) fn start_remote_command(spec: &RemoteStart<'_>) -> String {
    let encoded = STANDARD.encode(spec.script);
    let inner = if spec.use_systemd {
        format!(
            "systemd-run --user --scope -p RuntimeMaxSec={} sh -c 'echo $$ >\"$d/pid\"; exec bash \"$d/cmd.sh\"'",
            spec.timeout_secs
        )
    } else {
        format!(
            "sh -c 'echo $$ >\"$d/pid\"; exec timeout {} bash \"$d/cmd.sh\"'",
            spec.timeout_secs
        )
    };
    format!(
        "d=\"${{TMPDIR:-/tmp}}/dyna-jobs/{}\"; export d; mkdir -p \"$d\" \
         && printf %s {encoded} | base64 -d >\"$d/cmd.sh\" \
         && {{ ( setsid -w {inner} >\"$d/out\" 2>&1 </dev/null; \
         rc=$?; printf '%s %s\\n' \"$rc\" \"$(date +%s)\" >\"$d/exit.tmp\"; mv \"$d/exit.tmp\" \"$d/exit\" ) </dev/null >/dev/null 2>&1 & }}; \
         i=0; while [ ! -s \"$d/pid\" ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
         echo \"$d\"; cat \"$d/pid\"",
        spec.id
    )
}

fn exit_command(dir: &str) -> String {
    let path = quote(&format!("{dir}/exit"));
    format!("test -f {path} && cat {path}")
}

fn tail_command(dir: &str, bytes: usize) -> String {
    format!(
        "tail -c {bytes} {} | base64 -w0",
        quote(&format!("{dir}/out"))
    )
}

fn read_command(dir: &str, from: usize) -> String {
    format!(
        "tail -c +{} {} | head -c {READ_CAP} | base64 -w0",
        from + 1,
        quote(&format!("{dir}/out"))
    )
}

fn kill_command(pgid: i64) -> String {
    format!(
        "( kill -TERM -- -{pgid}; sleep 5; kill -KILL -- -{pgid} ) </dev/null >/dev/null 2>&1 &"
    )
}

async fn run_in(
    host: &dyn Host,
    place: Place<'_>,
    command: String,
    session_id: Option<&str>,
) -> Result<ShellOut, HostError> {
    match place {
        Place::Local(cwd) => {
            call_json(
                host,
                services::SHELL_LOCAL,
                "run",
                &json!({ "cwd": cwd, "command": command, "timeout_ms": 15_000, "session_id": session_id }),
            )
            .await
        }
        Place::Remote(host_id) => {
            call_json(
                host,
                COMPUTE_HOSTS_SERVICE,
                "exec",
                &json!({ "host_id": host_id, "argv": ["sh", "-c", command], "timeout_ms": 15_000 }),
            )
            .await
        }
    }
}

async fn run(host: &dyn Host, place: Place<'_>, command: String) -> Result<ShellOut, HostError> {
    run_in(host, place, command, None).await
}

pub(crate) enum Slice {
    Exited,
    Waiting,
    Cancelled,
}

pub(crate) async fn wait_slice(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
    session_id: &str,
    secs: u64,
) -> Result<Slice, HostError> {
    let exit = quote(&format!("{dir}/exit"));
    let command =
        format!("timeout {secs} sh -c 'while [ ! -e \"$1\" ]; do sleep 0.2; done' sh {exit}");
    let out = run_in(host, place, command, Some(session_id)).await?;
    Ok(match out.exit_code {
        0 => Slice::Exited,
        130 if out.stderr.contains("Command cancelled.") => Slice::Cancelled,
        _ => Slice::Waiting,
    })
}

fn parse_started(out: ShellOut) -> Result<Started, HostError> {
    let mut lines = out.stdout.lines();
    let dir = lines.next().unwrap_or("").trim().to_owned();
    let pgid = lines.next().and_then(|line| line.trim().parse().ok());
    match pgid {
        Some(pgid) if out.exit_code == 0 && !dir.is_empty() => Ok(Started { dir, pgid }),
        _ => Err(HostError::new(
            "start_failed",
            format!(
                "the command did not start (exit {}): {}",
                out.exit_code, out.stdout
            ),
        )),
    }
}

pub(crate) async fn start(
    host: &dyn Host,
    cwd: &str,
    id: &str,
    script: &str,
) -> Result<Started, HostError> {
    let out = run(host, Place::Local(cwd), start_command(id, script)).await?;
    parse_started(out)
}

pub(crate) async fn start_remote(
    host: &dyn Host,
    spec: RemoteStart<'_>,
) -> Result<Started, HostError> {
    let out = run(
        host,
        Place::Remote(spec.host_id),
        start_remote_command(&spec),
    )
    .await?;
    parse_started(out)
}

pub(crate) async fn probe_systemd_user(host: &dyn Host, host_id: &str) -> bool {
    run(
        host,
        Place::Remote(host_id),
        "systemd-run --user --scope true".to_owned(),
    )
    .await
    .is_ok_and(|out| out.exit_code == 0)
}

pub(crate) async fn exit_info(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
) -> Result<Option<ExitInfo>, HostError> {
    let out = run(host, place, exit_command(dir)).await?;
    if out.exit_code != 0 {
        return Ok(None);
    }
    let mut parts = out.stdout.split_whitespace();
    let code = parts.next().and_then(|s| s.parse().ok()).unwrap_or(-1);
    let ended_ms = parts
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|secs| *secs > 0)
        .map(|secs| secs.saturating_mul(1000));
    Ok(Some(ExitInfo { code, ended_ms }))
}

fn unpack(stdout: &str) -> Result<Vec<u8>, HostError> {
    STANDARD
        .decode(stdout.trim())
        .map_err(|error| HostError::new("output_unreadable", error.to_string()))
}

pub(crate) async fn tail(host: &dyn Host, place: Place<'_>, dir: &str, bytes: usize) -> Vec<u8> {
    match run(host, place, tail_command(dir, bytes)).await {
        Ok(out) => unpack(&out.stdout).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub(crate) async fn read_from(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
    from: usize,
) -> Result<Vec<u8>, HostError> {
    unpack(&run(host, place, read_command(dir, from)).await?.stdout)
}

pub(crate) async fn remove(host: &dyn Host, place: Place<'_>, dir: &str) {
    if dir.contains("/dyna-jobs/") {
        let _ = run(host, place, format!("rm -rf {}", quote(dir))).await;
    }
}

pub(crate) async fn kill(host: &dyn Host, place: Place<'_>, pgid: i64) {
    let _ = run(host, place, kill_command(pgid)).await;
}

pub(crate) async fn alive(host: &dyn Host, place: Place<'_>, pgid: i64) -> bool {
    run(host, place, format!("kill -0 -- -{pgid}"))
        .await
        .is_ok_and(|out| out.exit_code == 0)
}
