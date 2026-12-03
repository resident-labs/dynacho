use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::runtime::METHOD_SANDBOX_INVOKE_TOOL;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, call_json};
use crate::manifest::{READ_CAP, RUN_COMMAND};

#[derive(Clone, Copy)]
pub(crate) enum Place<'a> {
    Local(&'a str),
    Sandbox {
        service: &'a str,
        session_id: &'a str,
        cwd: Option<&'a str>,
    },
}

#[derive(Deserialize)]
struct ShellOut {
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    exit_code: i32,
}

pub(crate) struct ExitInfo {
    pub code: i32,
    pub ended_ms: Option<i64>,
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub(crate) fn start_command(dir: &str, script: &str) -> String {
    let dir = quote(dir);
    let encoded = STANDARD.encode(script);
    // Publish the process group before checking the marker. A concurrent Stop either
    // finds the group or leaves a marker that prevents the user command from starting.
    format!(
        "d={dir}; export d; mkdir -p \"$d\" \
         && printf %s {encoded} | base64 -d >\"$d/cmd.sh\" \
         && {{ setsid sh -c 'echo $$ >\"$d/pid\"; if [ -e \"$d/stop\" ]; then rc=130; else \
         shell=$(command -v bash || command -v sh); \"$shell\" \"$d/cmd.sh\"; rc=$?; fi; \
         printf \"%s %s\\n\" \"$rc\" \"$(date +%s)\" >\"$d/exit.tmp\"; mv \"$d/exit.tmp\" \"$d/exit\"' \
         >\"$d/out\" 2>&1 </dev/null & }}; \
         i=0; while [ ! -s \"$d/pid\" ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
         test -s \"$d/pid\""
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

pub(crate) fn kill_command(dir: &str) -> String {
    let dir = quote(dir);
    format!(
        "d={dir}; mkdir -p \"$d\" && : >\"$d/stop\" || exit 1; \
         if pid=$(cat \"$d/pid\" 2>/dev/null) && [ \"$pid\" -gt 1 ]; then \
         ( kill -TERM \"-$pid\"; sleep 5; kill -KILL \"-$pid\" ) </dev/null >/dev/null 2>&1 & fi"
    )
}

pub(crate) fn alive_command(dir: &str) -> String {
    format!(
        "pid=$(cat {} 2>/dev/null) && [ \"$pid\" -gt 1 ] && kill -0 \"-$pid\"",
        quote(&format!("{dir}/pid")),
    )
}

async fn run_in(
    host: &dyn Host,
    place: Place<'_>,
    command: String,
    session_id: Option<&str>,
) -> Result<ShellOut, HostError> {
    match place {
        Place::Local(cwd) => call_json(
            host,
            services::SHELL_LOCAL,
            "run",
            &json!({ "cwd": cwd, "command": command, "timeout_ms": 15_000, "session_id": session_id }),
        ).await,
        Place::Sandbox { service, session_id, cwd } => {
            let req = InvokeToolReq {
                session_id: session_id.to_owned(),
                tool_name: RUN_COMMAND.to_owned(),
                arguments: json!({ "cwd": cwd, "command": command }),
                host_only: false,
            };
            let res: InvokeToolRes = call_json(host, service, METHOD_SANDBOX_INVOKE_TOOL, &req).await?;
            let exit_code = res.exit_code.ok_or_else(|| HostError::new("sandbox_exec", res.summary))?;
            Ok(ShellOut { stdout: res.output, stderr: String::new(), exit_code })
        }
    }
}

async fn run(host: &dyn Host, place: Place<'_>, command: String) -> Result<ShellOut, HostError> {
    run_in(host, place, command, None).await
}

pub(crate) enum Slice {
    Exited(ExitInfo, Vec<u8>),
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
    let tail = tail_command(dir, crate::manifest::RESULT_TAIL + 1);
    let command = format!(
        "timeout {secs} sh -c 'while [ ! -e \"$1\" ]; do sleep 0.2; done' sh {exit} && cat {exit} && {tail}"
    );
    let out = run_in(host, place, command, Some(session_id)).await?;
    Ok(match out.exit_code {
        0 => {
            let (status, output) = out
                .stdout
                .split_once('\n')
                .ok_or_else(|| HostError::new("exit_unavailable", "job exit record unavailable"))?;
            Slice::Exited(parse_exit(status)?, unpack(output)?)
        }
        130 if out.stderr.contains("Command cancelled.") => Slice::Cancelled,
        _ => Slice::Waiting,
    })
}

pub(crate) async fn start(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
    script: &str,
) -> Result<(), HostError> {
    let out = run(host, place, start_command(dir, script)).await?;
    if out.exit_code == 0 {
        return Ok(());
    }
    Err(match place {
        Place::Local(_) => HostError::new(
            "start_failed",
            format!(
                "the command did not start (exit {}): {}",
                out.exit_code, out.stderr
            ),
        ),
        Place::Sandbox { .. } => HostError::new(
            "sandbox_jobs_unavailable",
            format!(
                "the sandbox could not start the detached shell runner (requires a Linux shell with setsid; exit {}): {}",
                out.exit_code, out.stdout
            ),
        ),
    })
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
    parse_exit(&out.stdout).map(Some)
}

fn parse_exit(status: &str) -> Result<ExitInfo, HostError> {
    let mut parts = status.split_whitespace();
    let code = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| HostError::new("exit_unavailable", "invalid job exit record"))?;
    let ended_ms = parts
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|secs| *secs > 0)
        .map(|secs| secs.saturating_mul(1000));
    Ok(ExitInfo { code, ended_ms })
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

pub(crate) async fn kill(host: &dyn Host, place: Place<'_>, dir: &str) {
    let _ = run(host, place, kill_command(dir)).await;
}

pub(crate) async fn alive(host: &dyn Host, place: Place<'_>, dir: &str) -> Result<bool, HostError> {
    let result = run(host, place, alive_command(dir)).await?;
    Ok(result.exit_code == 0)
}
