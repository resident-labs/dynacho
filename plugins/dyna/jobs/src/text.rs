use crate::store::{Job, JobState};

pub(crate) fn tail_lossy(bytes: &[u8], n: usize) -> (String, bool) {
    let start = bytes.len().saturating_sub(n);
    (
        String::from_utf8_lossy(&bytes[start..]).into_owned(),
        bytes.len() > n,
    )
}

pub(crate) fn output_page(bytes: &[u8], budget: usize, active: bool) -> (String, usize, bool) {
    let mut text = String::new();
    let mut consumed = 0;
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        let end = valid.floor_char_boundary(budget - text.len());
        text.push_str(&valid[..end]);
        consumed += end;
        if end < valid.len() {
            return (text, consumed, true);
        }
        let invalid = chunk.invalid();
        if invalid.is_empty() {
            continue;
        }
        if active
            && consumed + invalid.len() == bytes.len()
            && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none())
        {
            break;
        }
        let replacement = char::REPLACEMENT_CHARACTER;
        if budget - text.len() < replacement.len_utf8() {
            return (text, consumed, true);
        }
        text.push(replacement);
        consumed += invalid.len();
    }
    (text, consumed, false)
}

pub(crate) fn clip(text: &str, n: usize) -> String {
    let mut out: String = text.chars().take(n).collect();
    if text.chars().count() > n {
        out.push('…');
    }
    out
}

pub(crate) fn format_duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, secs % 3600 / 60)
    }
}

pub(crate) fn job_status(job: &Job, lasted: &str) -> String {
    match (job.state, job.exit_code) {
        (JobState::Running, _) => format!("running for {lasted}"),
        (state, Some(code)) => format!("{}, exit {code}, {lasted}", state.name()),
        (JobState::Failed, None) if job.cause.as_deref() == Some("timeout") => {
            format!("timed out after {lasted}")
        }
        (JobState::Cancelled, None) if job.stop_note.is_some() => {
            format!("cancellation requested, {lasted} elapsed")
        }
        (state, None) => format!("{}, {lasted}", state.name()),
    }
}
