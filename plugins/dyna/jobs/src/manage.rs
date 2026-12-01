use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode};
use crate::manifest::{LINK_CLIENT_SERVICE, SERVICE, STATUS_TAIL, STATUS_TAIL_ONE};
use crate::run::result;
use crate::shell;
use crate::store::{
    End, Job, JobState, delete_job, finish, get_job, list_jobs, session_jobs, update,
};
use crate::text::{clip, format_duration, tail_lossy};

const NO_JOBS: &str = "no jobs in this session";

#[derive(Deserialize)]
struct JobArgs {
    action: String,
    #[serde(default)]
    id: Option<String>,
}

async fn forward_manage(host: &dyn Host, arguments: Value) -> Result<InvokeToolRes, HostError> {
    call_json(
        host,
        LINK_CLIENT_SERVICE,
        "call",
        &json!({
            "service": SERVICE,
            "method": "link_host_manage",
            "payload": arguments,
        }),
    )
    .await
}

async fn own_job(host: &dyn Host, session_id: &str, id: Option<&str>) -> Result<Job, HostError> {
    let id = id.ok_or_else(|| HostError::new("invalid", "id is required"))?;
    match get_job(host, id).await? {
        Some(job) if job.session_id == session_id => Ok(job),
        _ => Err(HostError::new(
            "not_found",
            format!("no job '{id}' in this session"),
        )),
    }
}

async fn merge_guest_status(host: &dyn Host, local: String, arguments: Value) -> String {
    let Ok(remote) = forward_manage(host, arguments).await else {
        return local;
    };
    if !remote.ok || remote.output.is_empty() || remote.output == NO_JOBS {
        return local;
    }
    if local == NO_JOBS {
        remote.output
    } else {
        format!("{local}\n\n{}", remote.output)
    }
}

pub(crate) async fn job_tool(
    host: &dyn Host,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: JobArgs = decode(arguments.clone())?;
    if !matches!(args.action.as_str(), "status" | "output" | "cancel") {
        return Err(HostError::new(
            "invalid",
            format!(
                "unknown action '{}'; use status, output or cancel",
                args.action
            ),
        ));
    }
    if host.is_guest()
        && let Some(id) = args.id.as_deref()
        && get_job(host, id).await?.is_none()
    {
        return forward_manage(host, arguments).await;
    }
    let text = match args.action.as_str() {
        "status" => {
            let local = status(host, session_id, args.id.as_deref()).await?;
            if host.is_guest() && args.id.is_none() {
                merge_guest_status(host, local, arguments).await
            } else {
                local
            }
        }
        "output" => output(host, own_job(host, session_id, args.id.as_deref()).await?).await?,
        _ => cancel_one(host, own_job(host, session_id, args.id.as_deref()).await?).await?,
    };
    Ok(result(true, format!("job {}", args.action), text, None))
}

async fn describe(host: &dyn Host, job: &Job, tail_bytes: usize) -> String {
    let now = job.ended_ms.unwrap_or_else(|| host.now_ms());
    let lasted = format_duration(now - job.started_ms);
    let how = match (job.state, job.exit_code) {
        (JobState::Running, _) => format!("running for {lasted}"),
        (state, Some(code)) => format!("{}, exit {code}, {lasted}", state.name()),
        (state, None) => format!("{}, {lasted}", state.name()),
    };
    let on = job
        .host
        .as_deref()
        .map_or_else(String::new, |host_id| format!(" on {host_id}"));
    let raw = shell::tail(host, job.place(), &job.dir, tail_bytes + 1).await;
    let (tail, _) = tail_lossy(&raw, tail_bytes);
    format!(
        "job {} {how}{on}: {}\n{tail}",
        job.id,
        clip(&job.command, 100)
    )
}

async fn status(host: &dyn Host, session_id: &str, id: Option<&str>) -> Result<String, HostError> {
    if id.is_some() {
        let job = own_job(host, session_id, id).await?;
        return Ok(describe(host, &job, STATUS_TAIL_ONE).await);
    }
    let jobs = session_jobs(host, session_id).await?;
    if jobs.is_empty() {
        return Ok(NO_JOBS.to_owned());
    }
    let mut lines = Vec::new();
    for job in &jobs {
        lines.push(describe(host, job, STATUS_TAIL).await);
    }
    Ok(lines.join("\n\n"))
}

async fn output(host: &dyn Host, job: Job) -> Result<String, HostError> {
    let bytes = shell::read_from(host, job.place(), &job.dir, job.read_offset).await?;
    let from = job.read_offset;
    let advanced = update(host, &job.id, |row| {
        (row.read_offset == from).then(|| {
            row.read_offset += bytes.len();
        })
    })
    .await?;
    let fresh = String::from_utf8_lossy(&bytes);
    let note = match job.state {
        JobState::Running => "\n[the job is still running]".to_owned(),
        state => format!("\n[the job is {}]", state.name()),
    };
    if advanced.is_none() {
        return Ok(format!(
            "another read of this job ran at the same time; ask again{note}"
        ));
    }
    if fresh.is_empty() {
        return Ok(format!("no new output{note}"));
    }
    Ok(format!("{fresh}{note}"))
}

pub(crate) async fn cancel(host: &dyn Host, id: &str) -> Result<bool, HostError> {
    let end = End {
        state: JobState::Cancelled,
        code: None,
        cause: None,
        ended_ms: None,
    };
    let Some(job) = finish(host, id, end).await? else {
        return Ok(false);
    };
    shell::kill(host, job.place(), job.pgid).await;
    Ok(true)
}

async fn cancel_one(host: &dyn Host, job: Job) -> Result<String, HostError> {
    if cancel(host, &job.id).await? {
        return Ok(format!(
            "job {} cancelled; you will not be woken for it",
            job.id
        ));
    }
    Err(HostError::new(
        "not_running",
        format!("job {} already ended ({})", job.id, job.state.name()),
    ))
}

pub(crate) async fn session_closed(host: &dyn Host, payload: Value) -> Result<(), HostError> {
    #[derive(Deserialize)]
    struct Closed {
        #[serde(default)]
        closed: Vec<String>,
    }
    let event: Closed = decode(payload)?;
    for job in list_jobs(host).await? {
        if event.closed.contains(&job.session_id) {
            cancel(host, &job.id).await?;
            delete_job(host, &job).await?;
        }
    }
    Ok(())
}
