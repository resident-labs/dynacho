use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::runtime::METHOD_SANDBOX_INVOKE_TOOL;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, call_json};
use crate::manifest::{OUTPUT_PAGE_BYTES, RESULT_TAIL, RUN_COMMAND};

pub(crate) const SANDBOX_EXEC_NOT_DISPATCHED: &str = "sandbox_exec_not_dispatched";
pub(crate) const SHELL_LOCAL_UNAVAILABLE: &str = "shell_local_unavailable";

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

pub(crate) struct Completion {
    pub info: ExitInfo,
    pub output: Vec<u8>,
}

pub(crate) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

const GROUP_IDENTITY: &str = r#"
    group_identity() (
        set -f
        stat=$(cat "/proc/$1/stat") && boot=$(cat /proc/sys/kernel/random/boot_id) || exit 1
        stat=${stat##*) }
        set -- "$1" $stat
        [ "$#" -ge 21 ] && [ "$4" = "$1" ] && [ "$5" = "$1" ] || exit 1
        case "$2" in Z|X|x) exit 1;; esac
        case "${21}" in ""|*[!0-9]*) exit 1;; esac
        [ -n "$boot" ] || exit 1
        printf "%s %s\n" "${21}" "$boot"
    ) 2>/dev/null
"#;

pub(crate) fn start_command(dir: &str, script: &str, expiry_ms: i64) -> String {
    let dir = quote(dir);
    let encoded = STANDARD.encode(script);
    let expiry_secs = expiry_ms.div_euclid(1000);
    let record_cwd = if cfg!(all(
        not(target_arch = "wasm32"),
        any(feature = "native", test)
    )) {
        "&& { pwd -P 2>/dev/null >\"$d/cwd\" || :; } "
    } else {
        ""
    };
    let runner = quote(&format!(
        "{GROUP_IDENTITY}\n\
         record=$$; if identity=$(group_identity \"$$\"); then record=\"$$ $identity\"; fi; \
         printf '%s\\n' \"$record\" >\"$d/pid.tmp\" && mv \"$d/pid.tmp\" \"$d/pid\" || exit 1; \
         if [ \"$(date +%s)\" -lt \"$1\" ]; then \
         shell=$(command -v bash || command -v sh); \"$shell\" \"$d/cmd.sh\"; rc=$?; else rc=125; fi; \
         printf \"%s %s\\n\" \"$rc\" \"$(date +%s)\" >\"$d/exit.tmp\"; mv \"$d/exit.tmp\" \"$d/exit\""
    ));
    format!(
        "d={dir}; export d; mkdir -p \"$d\" \
         && printf %s {encoded} | base64 -d >\"$d/cmd.sh\" \
         {record_cwd}&& {{ setsid sh -c {runner} sh {expiry_secs} \
         >\"$d/out\" 2>&1 </dev/null & }}; \
         i=0; while {{ [ ! -f \"$d/pid\" ] || [ ! -s \"$d/pid\" ]; }} && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
         test -f \"$d/pid\" && test -s \"$d/pid\""
    )
}

fn tail_command(dir: &str, bytes: usize) -> String {
    format!(
        "tail -c {bytes} {} | base64 -w0",
        quote(&format!("{dir}/out"))
    )
}

fn read_command(dir: &str, from: usize) -> String {
    let path = quote(&format!("{dir}/out"));
    let read_bytes = OUTPUT_PAGE_BYTES + char::MAX.len_utf8();
    format!(
        "test -e {path} || exit 0; tail -c +{} {path} | head -c {read_bytes} | base64 -w0",
        from + 1,
    )
}

pub(crate) fn probe_command(dir: &str, stopping: bool) -> String {
    let dir = quote(dir);
    let check = r#"pid=${record%% *};
        case "$pid" in ""|*[!0-9]*) echo unverified; exit 0;; esac;
        if ! [ "$pid" -gt 1 ] 2>/dev/null; then echo unverified; exit 0; fi;
        if [ "$record" != "$pid" ]; then
            if ! current=$(group_identity "$pid") || [ "$record" != "$pid $current" ]; then
                echo unverified; exit 0
            fi
        fi; "#;
    let signal = if stopping {
        "if [ \"$has_exit\" = no ]; then kill -KILL \"-$pid\" 2>/dev/null || :; fi; "
    } else {
        ""
    };
    format!(
        "d={dir}; {GROUP_IDENTITY}\n has_exit=no; code=; ended=; \
         if [ -f \"$d/exit\" ]; then has_exit=yes; read -r code ended rest 2>/dev/null <\"$d/exit\" || :; fi; \
         if [ \"$code\" -ge -2147483648 ] 2>/dev/null && [ \"$code\" -le 2147483647 ] 2>/dev/null; then \
           printf 'exit %s %s\\n' \"$code\" \"$ended\"; \
         elif [ ! -s \"$d/pid\" ]; then echo pending; \
         elif record=$(cat \"$d/pid\" 2>/dev/null); then \
           {check}if kill -0 \"-$pid\" 2>/dev/null; then {signal}echo alive; else echo gone; fi; \
         else exit 1; fi"
    )
}

pub(crate) enum Process {
    Pending,
    Alive,
    Gone,
    Unverified,
    Exited(ExitInfo),
}

pub(crate) async fn probe(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
    stopping: bool,
) -> Result<Process, HostError> {
    let out = run(host, place, probe_command(dir, stopping)).await?;
    if out.exit_code == 0 {
        match out.stdout.trim() {
            "pending" => return Ok(Process::Pending),
            "alive" => return Ok(Process::Alive),
            "gone" => return Ok(Process::Gone),
            "unverified" => return Ok(Process::Unverified),
            status if status.starts_with("exit ") => {
                return parse_exit(status[5..].split_whitespace()).map(Process::Exited);
            }
            _ => {}
        }
    }
    Err(HostError::new(
        "job_probe_failed",
        "could not read the sandbox job state",
    ))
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
        )
        .await
        .map_err(|err| {
            if err.code == "service_not_found" {
                HostError::new(
                    SHELL_LOCAL_UNAVAILABLE,
                    "local shell execution is unavailable because service.shell_local is not mounted",
                )
            } else {
                err
            }
        }),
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

#[cfg(any(feature = "native", test))]
pub(crate) struct BoxedBootstrap {
    pub(crate) socket_name: String,
    pub(crate) digest: String,
}

#[cfg(any(feature = "native", test))]
pub(crate) async fn boxed_tools_bootstrap(
    host: &dyn Host,
    place: Place<'_>,
    command: String,
) -> Result<BoxedBootstrap, HostError> {
    let lower_hex =
        |s: &str, len| s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if matches!(place, Place::Sandbox { .. })
        && let Ok(out) = run(host, place, command).await
        && out.exit_code == 0
        && let Some((socket_name, digest)) = out.stdout.trim().split_once(' ')
        && socket_name
            .strip_prefix("tools-")
            .and_then(|name| name.strip_suffix(".sock"))
            .is_some_and(|suffix| lower_hex(suffix, 12))
        && lower_hex(digest, 64)
    {
        return Ok(BoxedBootstrap {
            socket_name: socket_name.to_owned(),
            digest: digest.to_owned(),
        });
    }
    Err(crate::boxed_tools::bootstrap_error())
}

#[cfg(all(not(target_arch = "wasm32"), any(feature = "native", test)))]
pub(crate) fn free_space_command(dir: &str) -> String {
    let cwd_file = quote(&format!("{dir}/cwd"));
    format!(
        "LC_ALL=C timeout -k 1s 1s sh -c 'record=$(head -c 4097 -- \"$1\" && printf .) || exit 1; \
         newline=$(printf \"\\nx\"); newline=${{newline%x}}; \
         case \"$record\" in /*\"$newline.\") ;; *) exit 1;; esac; [ \"${{#record}}\" -le 4097 ] || exit 1; \
         exec df -k --output=avail -- \"${{record%\"$newline.\"}}\"' sh {cwd_file} 2>/dev/null"
    )
}

#[cfg(all(not(target_arch = "wasm32"), any(feature = "native", test)))]
pub(crate) async fn free_space_kib(host: &dyn Host, place: Place<'_>, dir: &str) -> Option<u64> {
    let probe = run(host, place, free_space_command(dir));
    let out = tokio::time::timeout(std::time::Duration::from_secs(2), probe)
        .await
        .ok()?
        .ok()?;
    if out.exit_code != 0 || out.stdout.len() > 128 {
        return None;
    }
    let mut lines = out.stdout.lines();
    if lines.next()?.trim() != "Avail" {
        return None;
    }
    let available = lines.next()?.trim().parse().ok()?;
    lines.next().is_none().then_some(available)
}

pub(crate) enum Slice {
    Exited(Completion),
    Waiting,
    Cancelled,
}

fn collect_completion(dir: &str, exit: &str) -> String {
    let tail = tail_command(dir, RESULT_TAIL + 1);
    format!("cat {exit} && {tail}")
}

fn parse_completion(stdout: &str) -> Result<Completion, HostError> {
    let (status, output) = stdout
        .split_once('\n')
        .ok_or_else(|| HostError::new("exit_unavailable", "job exit record unavailable"))?;
    Ok(Completion {
        info: parse_exit(status.split_whitespace())?,
        output: unpack(output)?,
    })
}

const WAIT_FOR_EXIT: &str = "while [ ! -e \"$1\" ]; do sleep 0.2; done";

pub(crate) async fn wait_slice(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
    session_id: &str,
    secs: u64,
) -> Result<Slice, HostError> {
    let exit = quote(&format!("{dir}/exit"));
    let collect = collect_completion(dir, &exit);
    let command = format!("timeout {secs} sh -c '{WAIT_FOR_EXIT}' sh {exit} && {collect}");
    let out = run_in(host, place, command, Some(session_id)).await?;
    Ok(match out.exit_code {
        0 => Slice::Exited(parse_completion(&out.stdout)?),
        130 if out.stderr.contains("Command cancelled.") => Slice::Cancelled,
        code if code != 124 && matches!(place, Place::Sandbox { .. }) => {
            return Err(HostError::new(
                "sandbox_wait_failed",
                format!("the sandbox job wait exited with code {code}"),
            ));
        }
        _ => Slice::Waiting,
    })
}

pub(crate) enum Start {
    Acknowledged(Option<Completion>),
    Unconfirmed,
}

pub(crate) async fn start(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
    script: &str,
    expiry_ms: i64,
    foreground_ms: Option<u64>,
) -> Result<Start, HostError> {
    let launcher = start_command(dir, script, expiry_ms);
    let (command, marker) = match place {
        Place::Local(_) => (launcher, None),
        Place::Sandbox { .. } => {
            let job_id = dir.rsplit_once('/').map_or(dir, |(_, id)| id);
            let marker = format!("@dyna-job-result:{job_id}@");
            let command = sandbox_start_command(&launcher, &marker, foreground_ms);
            (command, Some(marker))
        }
    };
    let out = match run(host, place, command).await {
        Ok(out) => out,
        Err(error)
            if matches!(place, Place::Sandbox { .. })
                && error.code != SANDBOX_EXEC_NOT_DISPATCHED =>
        {
            return Ok(Start::Unconfirmed);
        }
        Err(error) => return Err(error),
    };
    if out.exit_code == 0 {
        let completion = marker.and_then(|marker| parse_launch_completion(&out.stdout, &marker));
        return Ok(Start::Acknowledged(completion));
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

pub(crate) fn sandbox_start_command(
    launcher: &str,
    marker: &str,
    foreground_ms: Option<u64>,
) -> String {
    let wait = match foreground_ms {
        // Only the collector is subject to this timeout; the job runs in its own process group.
        Some(ms) if ms > 0 => format!(
            "if [ ! -e \"$d/exit\" ]; then timeout {}.{:03}s sh -c '{WAIT_FOR_EXIT}' sh \"$d/exit\" || :; fi",
            ms / 1000,
            ms % 1000,
        ),
        Some(_) => ":".to_owned(),
        None => "if [ ! -e \"$d/exit\" ]; then sleep 0.2; fi".to_owned(),
    };
    let frame = quote(marker);
    let cap = RESULT_TAIL + 1;
    format!(
        "{launcher} && {{ {wait}; \
         if [ -e \"$d/exit\" ] && tmp=$(mktemp \"$d/inline-tail.XXXXXX\"); then \
         if status=$(cat \"$d/exit\") && tail -c {cap} \"$d/out\" >\"$tmp\" \
         && output=$(base64 -w0 <\"$tmp\"); then \
         printf '%s%s %s%s\\n' {frame} \"$status\" \"$output\" {frame}; fi; \
         rm -f \"$tmp\" || :; fi; }}"
    )
}

fn parse_launch_completion(stdout: &str, marker: &str) -> Option<Completion> {
    stdout.lines().find_map(|line| {
        let payload = line.strip_prefix(marker)?.strip_suffix(marker)?;
        let mut fields = payload.split(' ');
        let info = parse_exit(&mut fields).ok()?;
        info.ended_ms?;
        let output = STANDARD.decode(fields.next()?).ok()?;
        if fields.next().is_some() || output.len() > RESULT_TAIL + 1 {
            return None;
        }
        Some(Completion { info, output })
    })
}

fn parse_exit<'a>(mut parts: impl Iterator<Item = &'a str>) -> Result<ExitInfo, HostError> {
    let code = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| HostError::new("exit_unavailable", "invalid job exit record"))?;
    let ended_ms = parts
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|secs| *secs > 0)
        .and_then(|secs| secs.checked_mul(1_000));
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
    let out = run(host, place, read_command(dir, from)).await?;
    if out.exit_code != 0 || !out.stderr.is_empty() {
        return Err(HostError::new(
            "output_unreadable",
            "could not read job output",
        ));
    }
    unpack(&out.stdout)
}

pub(crate) async fn remove(host: &dyn Host, place: Place<'_>, dir: &str) {
    if dir.contains("/dyna-jobs/") {
        let _ = run(host, place, format!("rm -rf {}", quote(dir))).await;
    }
}
