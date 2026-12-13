use nacho_contracts::tools::InvokeToolRes;
use serde::Deserialize;
use serde_json::Value;

use crate::host::{Host, HostError, decode};
use crate::manifest::{OUTPUT_PAGE_BYTES, STATUS_TAIL, STATUS_TAIL_ONE};
use crate::poll::schedule;
use crate::run::result;
use crate::shell;
use crate::store::{
    Job, JobKind, JobState, delete_job, get_job, has_background_key, list_jobs, put_job,
    session_jobs, update,
};
use crate::text::{clip, format_duration, output_page, tail_lossy};

const NO_JOBS: &str = "no jobs in this session";
const LEGACY_LOST_NOTE: &str = "This job predates sandbox-only execution; no host process was probed or signalled, so it may still be running.";
const LEGACY_OUTPUT_UNAVAILABLE: &str = "[historical host output is unavailable]";

#[derive(Deserialize)]
struct JobArgs {
    action: String,
    #[serde(default)]
    id: Option<String>,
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

pub(crate) async fn job_tool(
    host: &dyn Host,
    session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: JobArgs = decode(arguments)?;
    if !matches!(args.action.as_str(), "status" | "output" | "cancel") {
        return Err(HostError::new(
            "invalid",
            format!(
                "unknown action '{}'; use status, output or cancel",
                args.action
            ),
        ));
    }
    let text = match args.action.as_str() {
        "status" => status(host, session_id, args.id.as_deref()).await?,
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
    if job.is_legacy_local() {
        let detail = if job.state == JobState::Lost {
            LEGACY_LOST_NOTE
        } else {
            LEGACY_OUTPUT_UNAVAILABLE
        };
        return format!(
            "job {} {how}: {}\n{detail}",
            job.id,
            clip(&job.command, 100)
        );
    }
    let raw = if job.kind == crate::store::JobKind::BoxedScript {
        match host
            .boxed_runs()
            .tail_snapshot(&job.session_id, &job.id, tail_bytes + 1)
        {
            Some((bytes, _, _)) => bytes,
            None => job
                .stream_tail
                .as_ref()
                .map_or_else(Vec::new, |tail| tail.text.as_bytes().to_vec()),
        }
    } else {
        match (&job.dir, job.place()) {
            (Some(dir), Some(place)) => shell::tail(host, place, dir, tail_bytes + 1).await,
            _ => Vec::new(),
        }
    };
    let (tail, _) = tail_lossy(&raw, tail_bytes);
    let note = job.stop_note.map_or("", crate::store::StopNote::message);
    let separator = if note.is_empty() { "" } else { "\n" };
    format!(
        "job {} {how}: {}{separator}{note}\n{tail}",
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
    if job.is_legacy_local() {
        return Err(HostError::new(
            "legacy_local_unsupported",
            "output for historical local jobs cannot be read from the host",
        ));
    }
    let (bytes, actual_start, skipped_bytes) = if job.kind == crate::store::JobKind::BoxedScript {
        read_stream_output(host, &job)?
    } else {
        let bytes = match (&job.dir, job.place()) {
            (Some(dir), Some(place)) => shell::read_from(host, place, dir, job.read_offset).await?,
            _ => Vec::new(),
        };
        (bytes, job.read_offset, 0)
    };
    let (fresh, consumed, has_more) = output_page(&bytes, OUTPUT_PAGE_BYTES, job.state.active());
    let from = job.read_offset;
    let next_offset = actual_start.saturating_add(consumed);
    let advanced = update(host, &job.id, |row| {
        (row.read_offset == from).then(|| {
            row.read_offset = next_offset;
        })
    })
    .await?;
    let note = match job.state {
        JobState::Running => "\n[the job is still running]".to_owned(),
        state => format!("\n[the job is {}]", state.name()),
    };
    if advanced.is_none() {
        return Ok(format!(
            "another read of this job ran at the same time; ask again{note}"
        ));
    }
    let prefix = if skipped_bytes > 0 {
        format!("[{skipped_bytes} bytes of earlier output were evicted from the retained buffer]\n")
    } else {
        String::new()
    };
    if fresh.is_empty() {
        return Ok(format!("{prefix}no new output{note}"));
    }
    let more = if has_more {
        "\n[more output available; call job output again]"
    } else {
        ""
    };
    Ok(format!("{prefix}{fresh}{more}{note}"))
}

fn read_stream_output(host: &dyn Host, job: &Job) -> Result<(Vec<u8>, usize, usize), HostError> {
    if let Some(read) = host
        .boxed_runs()
        .read_page(&job.session_id, &job.id, job.read_offset)
    {
        return Ok((read.bytes, read.actual_start, read.skipped_bytes));
    }
    if let Some(tail) = job.stream_tail.as_ref() {
        let tail_start = usize::try_from(tail.start_offset).unwrap_or(usize::MAX);
        let raw = tail.text.as_bytes();
        if job.read_offset < tail_start {
            return Ok((raw.to_vec(), tail_start, tail_start - job.read_offset));
        }
        let local = job.read_offset - tail_start;
        let bytes = raw.get(local..).unwrap_or(&[]).to_vec();
        return Ok((bytes, job.read_offset, 0));
    }
    if job.dir.is_none() {
        return Ok((Vec::new(), job.read_offset, 0));
    }
    Err(HostError::new(
        "stream_output_unavailable",
        "stream output is no longer available after host restart",
    ))
}

pub(crate) async fn request_stop(
    host: &dyn Host,
    id: &str,
    foreground_only: bool,
    cause: &str,
) -> Result<bool, HostError> {
    request_stop_gated(host, id, cause, |_row, is_bg| !foreground_only || !is_bg).await
}

pub(crate) async fn request_stop_if(
    host: &dyn Host,
    id: &str,
    cause: &str,
    applies: impl FnOnce(&Job) -> bool,
) -> Result<bool, HostError> {
    request_stop_gated(host, id, cause, |row, _is_bg| applies(row)).await
}

async fn request_stop_gated(
    host: &dyn Host,
    id: &str,
    cause: &str,
    applies: impl FnOnce(&Job, bool) -> bool,
) -> Result<bool, HostError> {
    let updated = {
        let _hold = host.gate().hold().await;
        let Some(mut row) = get_job(host, id).await? else {
            return Ok(false);
        };
        let is_bg = if row.kind == JobKind::BoxedScript {
            has_background_key(host, &row.session_id, id).await?
        } else {
            row.wake_on_completion
        };
        if !applies(&row, is_bg) {
            None
        } else if row.state.in_flight() {
            row.state = JobState::Stopping;
            row.cause = Some(cause.to_owned());
            put_job(host, &row).await?;
            Some(row)
        } else if row.state == JobState::Stopping
            && is_bg
            && row.cause.as_deref() != Some("cancelled")
            && cause == "cancelled"
        {
            row.cause = Some(cause.to_owned());
            put_job(host, &row).await?;
            Some(row)
        } else {
            None
        }
    };
    if let Some(job) = updated {
        crate::boxed_tools::discard_images(host, &job);
        crate::boxed_tools::revoke(host, &job);
        host.pending_ensures().remove(&job.id);
        schedule(host, id, 0).await;
        return Ok(true);
    }
    Ok(false)
}

async fn cancel_one(host: &dyn Host, job: Job) -> Result<String, HostError> {
    if request_stop(host, &job.id, false, "cancelled").await? {
        return Ok(format!("job {}: stop requested", job.id));
    }
    Err(HostError::new(
        "not_running",
        format!("job {} already ended ({})", job.id, job.state.name()),
    ))
}

pub(crate) async fn cancel_foreground(host: &dyn Host, session_id: &str) -> Result<(), HostError> {
    let jobs = {
        let _hold = host.gate().hold().await;
        session_jobs(host, session_id).await?
    };
    for job in jobs {
        if job.state.in_flight() {
            request_stop(host, &job.id, true, "cancelled").await?;
        }
    }
    Ok(())
}

pub(crate) async fn session_closed(host: &dyn Host, payload: Value) -> Result<(), HostError> {
    #[derive(Deserialize)]
    struct Closed {
        #[serde(default)]
        closed: Vec<String>,
    }
    let event: Closed = decode(payload)?;
    for sid in &event.closed {
        crate::boxed_tools::revoke_session(host, sid);
    }
    let jobs = {
        let _hold = host.gate().hold().await;
        for sid in &event.closed {
            host.pending_ensures().cancel_session(sid);
        }
        list_jobs(host).await?
    };
    for job in jobs {
        if !event.closed.contains(&job.session_id) {
            continue;
        }
        let stopping =
            job.state.active() && request_stop(host, &job.id, false, "cancelled").await?;
        if !stopping {
            delete_job(host, &job).await?;
        }
    }
    Ok(())
}
