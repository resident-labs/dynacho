use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode};
use crate::host_job;
use crate::manifest::{
    FOREGROUND_MS, LINK_CLIENT_SERVICE, MAX_RUNNING, POLL_FIRST_MS, RESULT_TAIL, ROOMS_SERVICE,
    SERVICE, SLICE_SECS, TIMEOUT_CAP_MS,
};
use crate::poll::{capped, schedule};
use crate::shell::{self, Slice};
use crate::state::JobsState;
use crate::store::{Job, JobState, finish, insert_job, prune_finished, session_jobs, update};
use crate::text::{format_duration, tail_lossy};

#[derive(Deserialize)]
pub(crate) struct RunArgs {
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) timeout_ms: Option<i64>,
    #[serde(default)]
    pub(crate) host: Option<String>,
}

#[derive(Deserialize)]
struct SessionRoom {
    room_id: Option<String>,
}

#[derive(Deserialize)]
struct SessionProject {
    project: Option<ProjectRoot>,
}

#[derive(Deserialize)]
struct ProjectRoot {
    root_path: String,
}

pub(crate) fn result(
    ok: bool,
    summary: String,
    output: String,
    exit_code: Option<i32>,
) -> InvokeToolRes {
    InvokeToolRes {
        ok,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("local".to_owned()),
        exit_code,
    }
}

async fn project_root(host: &dyn Host, session_id: &str) -> Result<String, HostError> {
    let found: SessionProject = call_json(
        host,
        nacho_contracts::services::PROJECTS,
        "get_session_project",
        &json!({ "session_id": session_id }),
    )
    .await?;
    found
        .project
        .map(|project| project.root_path)
        .ok_or_else(|| {
            HostError::new(
                "no_project",
                "this session has no project, so there is no directory to run the command in",
            )
        })
}

pub(crate) async fn session_room(host: &dyn Host, session_id: &str) -> Result<String, HostError> {
    let found: SessionRoom = call_json(
        host,
        ROOMS_SERVICE,
        "get_session_room",
        &json!({ "session_id": session_id }),
    )
    .await?;
    found.room_id.ok_or_else(|| {
        HostError::new(
            "session_not_found",
            format!("session '{session_id}' is not registered in any room"),
        )
    })
}

pub(crate) async fn check_capacity(host: &dyn Host, session_id: &str) -> Result<(), HostError> {
    let running = session_jobs(host, session_id)
        .await?
        .iter()
        .filter(|job| job.state == JobState::Running)
        .count();
    if running >= MAX_RUNNING {
        return Err(HostError::new(
            "too_many_jobs",
            format!(
                "{MAX_RUNNING} jobs are already running for this session; wait for one to end or cancel one"
            ),
        ));
    }
    prune_finished(host, session_id).await
}

async fn run_on_host(
    host: &dyn Host,
    session_id: &str,
    target: String,
    args: RunArgs,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    if host.is_guest() {
        return call_json(
            host,
            LINK_CLIENT_SERVICE,
            "call",
            &json!({
                "service": SERVICE,
                "method": "link_host_job",
                "payload": arguments,
            }),
        )
        .await;
    }
    host_job::submit_host_command(host, session_id, target, args).await
}

pub(crate) async fn run_command(
    state: &JobsState,
    host: &dyn Host,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: RunArgs = decode(arguments.clone())?;
    if args.command.trim().is_empty() {
        return Err(HostError::new("invalid", "command must not be empty"));
    }
    if let Some(target) = args
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
    {
        return run_on_host(host, session_id, target, args, arguments).await;
    }
    let cwd = project_root(host, session_id).await?;
    let room_id = session_room(host, session_id).await?;
    check_capacity(host, session_id).await?;
    let id = state.next_id(host.now_ms());
    let started = shell::start(host, &cwd, &id, &args.command).await?;
    let job = Job {
        id,
        session_id: session_id.to_owned(),
        room_id,
        command: args.command,
        description: args.description.unwrap_or_default(),
        started_ms: host.now_ms(),
        state: JobState::Running,
        exit_code: None,
        pgid: started.pgid,
        dir: started.dir,
        background: false,
        woken: false,
        timeout_ms: args.timeout_ms.map(|ms| ms.clamp(1, TIMEOUT_CAP_MS)),
        cause: None,
        ended_ms: None,
        read_offset: 0,
        polls: 0,
        host: None,
    };
    insert_job(host, &job).await?;
    wait_foreground(host, &job).await
}

#[derive(Deserialize)]
struct Sender {
    kind: String,
    name: String,
}

#[derive(Deserialize)]
struct Interrupt {
    from: Option<Sender>,
}

async fn interrupted(host: &dyn Host, session_id: &str) -> Option<String> {
    let res: Interrupt = call_json(
        host,
        ROOMS_SERVICE,
        "interrupt_pending",
        &json!({ "session_id": session_id }),
    )
    .await
    .ok()?;
    let from = res.from?;
    Some(match from.kind.as_str() {
        "owner" => "The owner".to_owned(),
        "parent" => format!("Your parent {}", from.name),
        _ => format!("{}, above you,", from.name),
    })
}

fn slice_secs(job: &Job, now_ms: i64) -> u64 {
    let spent = now_ms - job.started_ms;
    let left = job
        .timeout_ms
        .map_or(FOREGROUND_MS, |limit| limit.min(FOREGROUND_MS))
        - spent;
    u64::try_from((left + 999) / 1000)
        .unwrap_or(1)
        .clamp(1, SLICE_SECS)
}

async fn expired(
    host: &dyn Host,
    job: &Job,
    now_ms: i64,
) -> Option<Result<InvokeToolRes, HostError>> {
    if job.timed_out(now_ms) {
        return Some(timed_out(host, job).await);
    }
    if now_ms - job.started_ms >= FOREGROUND_MS {
        return Some(background(host, job, None).await);
    }
    None
}

pub(crate) async fn wait_foreground(
    host: &dyn Host,
    job: &Job,
) -> Result<InvokeToolRes, HostError> {
    loop {
        let now = host.now_ms();
        if let Some(res) = expired(host, job, now).await {
            return res;
        }
        if let Some(who) = interrupted(host, &job.session_id).await {
            return background(host, job, Some(&who)).await;
        }
        match shell::wait_slice(
            host,
            job.place(),
            &job.dir,
            &job.session_id,
            slice_secs(job, now),
        )
        .await
        {
            Ok(Slice::Waiting) => {}
            Ok(Slice::Cancelled) => return cancelled(host, job).await,
            Ok(Slice::Exited) => return exit_found(host, job).await,
            Err(_) => return background(host, job, None).await,
        }
    }
}

async fn exit_found(host: &dyn Host, job: &Job) -> Result<InvokeToolRes, HostError> {
    match shell::exit_code(host, job.place(), &job.dir).await {
        Ok(Some(code)) => exited(host, job, code).await,
        _ => background(host, job, None).await,
    }
}

async fn cancelled(host: &dyn Host, job: &Job) -> Result<InvokeToolRes, HostError> {
    shell::kill(host, job.place(), job.pgid).await;
    finish(host, &job.id, (JobState::Cancelled, None, None)).await?;
    let text = "Command cancelled.".to_owned();
    Ok(result(false, text.clone(), text, None))
}

async fn output_of(host: &dyn Host, job: &Job) -> String {
    let raw = shell::tail(host, job.place(), &job.dir, RESULT_TAIL + 1).await;
    let (shown, cut) = tail_lossy(&raw, RESULT_TAIL);
    if cut {
        format!(
            "[output cut to the last 8 KiB; full output: {}]\n{shown}",
            job.out_path()
        )
    } else {
        shown
    }
}

async fn exited(host: &dyn Host, job: &Job, code: i32) -> Result<InvokeToolRes, HostError> {
    let state = if code == 0 {
        JobState::Done
    } else {
        JobState::Failed
    };
    finish(host, &job.id, (state, Some(code), None)).await?;
    let summary = match job.description.trim() {
        "" => format!("Command exited with code {code}"),
        text => text.to_owned(),
    };
    Ok(result(
        code == 0,
        summary,
        output_of(host, job).await,
        Some(code),
    ))
}

async fn timed_out(host: &dyn Host, job: &Job) -> Result<InvokeToolRes, HostError> {
    shell::kill(host, job.place(), job.pgid).await;
    finish(host, &job.id, (JobState::Failed, None, Some("timeout"))).await?;
    let lasted = format_duration(host.now_ms() - job.started_ms);
    let summary = format!("Command stopped by its timeout after {lasted}");
    Ok(result(false, summary, output_of(host, job).await, None))
}

async fn background(
    host: &dyn Host,
    job: &Job,
    sender: Option<&str>,
) -> Result<InvokeToolRes, HostError> {
    let moved = update(host, &job.id, |row| {
        (row.state == JobState::Running).then(|| {
            row.background = true;
        })
    })
    .await?;
    if moved.is_some() {
        schedule(host, &job.id, capped(job, POLL_FIRST_MS, host.now_ms())).await;
    }
    let keeps = "where it keeps running. job output reads its new output, and Dyna will wake you when it completes.";
    let text = match sender {
        None => format!("[job {}] moved to the background, {keeps}", job.id),
        Some(who) => format!(
            "[job {}] {who} sent you a message, so this command moved to the background, {keeps}",
            job.id
        ),
    };
    Ok(result(
        true,
        "Moved to the background".to_owned(),
        text,
        None,
    ))
}
