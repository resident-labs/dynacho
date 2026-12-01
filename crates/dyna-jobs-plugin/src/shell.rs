use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, call_json};
use crate::manifest::READ_CAP;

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

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub(crate) fn start_command(id: &str, script: &str) -> String {
    let encoded = STANDARD.encode(script);
    format!(
        "d=\"${{TMPDIR:-/tmp}}/dyna-jobs/{id}\"; export d; mkdir -p \"$d\" \
         && printf %s {encoded} | base64 -d >\"$d/cmd.sh\" \
         && {{ ( setsid -w sh -c 'echo $$ >\"$d/pid\"; exec bash \"$d/cmd.sh\"' >\"$d/out\" 2>&1 </dev/null; \
         echo $? >\"$d/exit.tmp\"; mv \"$d/exit.tmp\" \"$d/exit\" ) </dev/null >/dev/null 2>&1 & }}; \
         i=0; while [ ! -s \"$d/pid\" ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
         echo \"$d\"; cat \"$d/pid\""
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

async fn run_as(
    host: &dyn Host,
    cwd: &str,
    command: String,
    session_id: Option<&str>,
) -> Result<ShellOut, HostError> {
    call_json(
        host,
        services::SHELL_LOCAL,
        "run",
        &json!({ "cwd": cwd, "command": command, "timeout_ms": 15_000, "session_id": session_id }),
    )
    .await
}

async fn run(host: &dyn Host, cwd: &str, command: String) -> Result<ShellOut, HostError> {
    run_as(host, cwd, command, None).await
}

pub(crate) enum Slice {
    Exited,
    Waiting,
    Cancelled,
}

pub(crate) async fn wait_slice(
    host: &dyn Host,
    dir: &str,
    session_id: &str,
    secs: u64,
) -> Result<Slice, HostError> {
    let exit = quote(&format!("{dir}/exit"));
    let command =
        format!("timeout {secs} sh -c 'while [ ! -e \"$1\" ]; do sleep 0.2; done' sh {exit}");
    let out = run_as(host, "/", command, Some(session_id)).await?;
    Ok(match out.exit_code {
        0 => Slice::Exited,
        130 if out.stderr.contains("Command cancelled.") => Slice::Cancelled,
        _ => Slice::Waiting,
    })
}

pub(crate) async fn start(
    host: &dyn Host,
    cwd: &str,
    id: &str,
    script: &str,
) -> Result<Started, HostError> {
    let out = run(host, cwd, start_command(id, script)).await?;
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

pub(crate) async fn exit_code(host: &dyn Host, dir: &str) -> Result<Option<i32>, HostError> {
    let out = run(host, "/", exit_command(dir)).await?;
    if out.exit_code != 0 {
        return Ok(None);
    }
    Ok(Some(out.stdout.trim().parse().unwrap_or(-1)))
}

fn unpack(stdout: &str) -> Result<Vec<u8>, HostError> {
    STANDARD
        .decode(stdout.trim())
        .map_err(|error| HostError::new("output_unreadable", error.to_string()))
}

pub(crate) async fn tail(host: &dyn Host, dir: &str, bytes: usize) -> Vec<u8> {
    match run(host, "/", tail_command(dir, bytes)).await {
        Ok(out) => unpack(&out.stdout).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub(crate) async fn read_from(
    host: &dyn Host,
    dir: &str,
    from: usize,
) -> Result<Vec<u8>, HostError> {
    unpack(&run(host, "/", read_command(dir, from)).await?.stdout)
}

pub(crate) async fn remove(host: &dyn Host, dir: &str) {
    if dir.contains("/dyna-jobs/") {
        let _ = run(host, "/", format!("rm -rf {}", quote(dir))).await;
    }
}

pub(crate) async fn kill(host: &dyn Host, pgid: i64) {
    let _ = run(host, "/", kill_command(pgid)).await;
}

pub(crate) async fn alive(host: &dyn Host, pgid: i64) -> bool {
    run(host, "/", format!("kill -0 -- -{pgid}"))
        .await
        .is_ok_and(|out| out.exit_code == 0)
}
