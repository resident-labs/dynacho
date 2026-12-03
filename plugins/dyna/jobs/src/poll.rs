use dyna_session_contracts::{DeliverReq, METHOD_DELIVER, SESSION_INBOX};
use nacho_contracts::services;
use serde_json::json;

use crate::host::{Host, HostError, call_void};
use crate::manifest::{
    GONE_RECHECK_MS, ID, POLL_LOCAL_MS, TOPIC_POLL, WAKE_RETRY_MS, WAKE_TAIL, timer_id,
};
use crate::shell::{self, ExitInfo};
use crate::store::{End, Job, JobState, finish, get_job, list_jobs, update};
use crate::text::{format_duration, tail_lossy};

pub(crate) async fn schedule(host: &dyn Host, id: &str, delay_ms: u64) {
    let req = json!({
        "timer_id": timer_id(id),
        "delay_ms": delay_ms,
        "topic": TOPIC_POLL,
        "payload": { "job_id": id },
        "owner_plugin_id": ID,
    });
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) async fn cancel_timers(host: &dyn Host) {
    let req = json!({ "owner_plugin_id": ID });
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}

pub(crate) fn capped(job: &Job, delay_ms: u64, now_ms: i64) -> u64 {
    match job.timeout_ms {
        Some(limit) => {
            let left = u64::try_from(limit - (now_ms - job.started_ms)).unwrap_or(0);
            delay_ms.min(left.max(50))
        }
        None => delay_ms,
    }
}

pub(crate) fn poll_interval(_job: &Job) -> u64 {
    POLL_LOCAL_MS
}

async fn reschedule(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    let _ = update(host, &job.id, |row| {
        row.polls += 1;
        Some(row.polls)
    })
    .await?;
    schedule(
        host,
        &job.id,
        capped(job, poll_interval(job), host.now_ms()),
    )
    .await;
    Ok(())
}

async fn notice_text(host: &dyn Host, job: &Job) -> String {
    let lasted = format_duration(job.ended_ms.unwrap_or(job.started_ms) - job.started_ms);
    let head = match (job.state, job.cause.as_deref(), job.exit_code) {
        (JobState::Lost, _, _) => {
            format!("job {} lost: the process is gone; output so far:", job.id)
        }
        (_, Some("timeout"), _) => format!(
            "job {} stopped by its timeout after {lasted}: {}",
            job.id,
            job.label()
        ),
        (_, _, code) => format!(
            "job {} ended, exit {}, {lasted}: {}",
            job.id,
            code.unwrap_or(-1),
            job.label()
        ),
    };
    let Some(dir) = &job.dir else {
        return head;
    };
    let raw = shell::tail(host, job.place(), dir, WAKE_TAIL + 1).await;
    let (tail, _) = tail_lossy(&raw, WAKE_TAIL);
    format!("{head}\n{tail}\nfull output: {dir}/out")
}

pub(crate) async fn wake(host: &dyn Host, job: &Job) -> Result<bool, HostError> {
    let claimed = update(host, &job.id, |row| {
        (!row.woken).then(|| {
            row.woken = true;
        })
    })
    .await?;
    if claimed.is_none() {
        return Ok(true);
    }
    let fresh = get_job(host, &job.id).await?.unwrap_or_else(|| job.clone());
    let text = notice_text(host, &fresh).await;
    let req = DeliverReq {
        session_id: fresh.session_id,
        text,
        kind: "job".to_owned(),
        wake: true,
        immediate: true,
        dedupe_key: Some(fresh.id),
        ..DeliverReq::default()
    };
    let posted = call_void(host, SESSION_INBOX, METHOD_DELIVER, &req)
        .await
        .is_ok();
    if !posted {
        update(host, &job.id, |row| {
            row.woken = false;
            Some(())
        })
        .await?;
    }
    Ok(posted)
}

async fn wake_or_retry(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    if !wake(host, job).await? {
        schedule(host, &job.id, WAKE_RETRY_MS).await;
    }
    Ok(())
}

async fn end(host: &dyn Host, job: &Job, how: End<'_>) -> Result<(), HostError> {
    if how.cause == Some("timeout")
        && let Some(dir) = &job.dir
    {
        shell::kill(host, job.place(), dir).await;
    }
    match finish(host, &job.id, how).await? {
        Some(row) => wake_or_retry(host, &row).await,
        None => Ok(()),
    }
}

async fn ended(host: &dyn Host, job: &Job, info: ExitInfo) -> Result<(), HostError> {
    let state = if info.code == 0 {
        JobState::Done
    } else {
        JobState::Failed
    };
    end(
        host,
        job,
        End {
            state,
            code: Some(info.code),
            cause: None,
            ended_ms: info.ended_ms,
        },
    )
    .await
}

async fn lost(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    end(
        host,
        job,
        End {
            state: JobState::Lost,
            code: None,
            cause: None,
            ended_ms: None,
        },
    )
    .await
}

async fn gone(host: &dyn Host, job: &Job, dir: &str) -> Result<(), HostError> {
    host.sleep(GONE_RECHECK_MS).await;
    if let Some(info) = shell::exit_info(host, job.place(), dir).await? {
        return ended(host, job, info).await;
    }
    // A launch request from the old controller may still reach the sandbox.
    if job.state == JobState::Launching {
        if shell::alive(host, job.place(), dir).await? {
            return reschedule(host, job).await;
        }
        shell::kill(host, job.place(), dir).await;
    }
    lost(host, job).await
}

async fn poll_running(host: &dyn Host, job: &Job) -> Result<(), HostError> {
    if !job.background {
        return Ok(());
    }
    let Some(dir) = &job.dir else {
        return lost(host, job).await;
    };
    let alive = shell::alive(host, job.place(), dir).await?;
    if let Some(info) = shell::exit_info(host, job.place(), dir).await? {
        return ended(host, job, info).await;
    }
    if job.timed_out(host.now_ms()) {
        return end(
            host,
            job,
            End {
                state: JobState::Failed,
                code: None,
                cause: Some("timeout"),
                ended_ms: None,
            },
        )
        .await;
    }
    if !alive {
        return gone(host, job, dir).await;
    }
    if job.state == JobState::Launching {
        update(host, &job.id, |row| {
            (row.state == JobState::Launching).then(|| row.state = JobState::Running)
        })
        .await?;
    }
    reschedule(host, job).await
}

pub(crate) async fn poll(host: &dyn Host, id: &str) -> Result<(), HostError> {
    let Some(job) = get_job(host, id).await? else {
        return Ok(());
    };
    match job.state {
        JobState::Launching | JobState::Running => poll_running(host, &job).await,
        JobState::Cancelled => Ok(()),
        _ if job.background && !job.woken => wake_or_retry(host, &job).await,
        _ => Ok(()),
    }
}

pub(crate) async fn reconcile(host: &dyn Host) -> Result<(), HostError> {
    for job in list_jobs(host).await? {
        if job.state.active() && !job.background {
            let _ = update(host, &job.id, |row| {
                row.state.active().then(|| row.background = true)
            })
            .await;
        }
        if job.state.active() || (job.background && !job.woken && job.state != JobState::Cancelled)
        {
            schedule(host, &job.id, 0).await;
        }
    }
    Ok(())
}
