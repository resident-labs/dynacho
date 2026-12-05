use dyna_room::handoff::{
    HANDOFF_MARKS_PAGE, HandoffMark, HandoffMarkersReq, HandoffMarkersRes, could_carry_inline,
};
use nacho_contracts::session::SessionEvent;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::history::read_page;
use crate::host::{Host, HostError};
use crate::store::{NS_SESS, del_kv, get_kv, get_session_room, put_kv};

#[derive(Deserialize, Serialize)]
struct PendingInput {
    after_seq: u64,
    prefix_bytes: usize,
    prompt_bytes: usize,
    prompt_digest: [u8; 32],
}

fn pending_key(session_id: &str) -> String {
    format!("handoff_input/{session_id}")
}

fn mark_key(session_id: &str, seq: u64) -> String {
    format!("handoff_mark/{session_id}/{seq}")
}

pub(crate) fn prompt_digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

pub(crate) fn matches_prompt_content(
    content: &str,
    prompt_bytes: usize,
    expected_digest: &[u8; 32],
) -> bool {
    let Some((prompt, suffix)) = content.split_at_checked(prompt_bytes) else {
        return false;
    };
    (suffix.is_empty() || (suffix.starts_with("\n\n[Attachments: ") && suffix.ends_with(']')))
        && prompt_digest(prompt) == *expected_digest
}

pub(crate) async fn find_first_user_message<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    mut after_seq: u64,
) -> Result<Option<SessionEvent>, HostError> {
    loop {
        let events = read_page(host, session_id, after_seq, HANDOFF_MARKS_PAGE).await?;
        let Some(last_seq) = events.last().map(|event| event.seq) else {
            return Ok(None);
        };
        if let Some(event) = events.into_iter().find(|event| event.kind == "user_message") {
            return Ok(Some(event));
        }
        if last_seq <= after_seq {
            return Ok(None);
        }
        after_seq = last_seq;
    }
}

pub(crate) async fn prepare<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    after_seq: u64,
    prefix_bytes: usize,
    prompt: &str,
) -> Result<(), HostError> {
    let pending = PendingInput {
        after_seq,
        prefix_bytes,
        prompt_bytes: prompt.len(),
        prompt_digest: prompt_digest(prompt),
    };
    put_kv(host, NS_SESS, &pending_key(session_id), &pending).await
}

pub(crate) async fn reconcile<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let key = pending_key(session_id);
    let Some(pending) = get_kv::<_, PendingInput>(host, NS_SESS, &key).await? else {
        return Ok(());
    };
    if let Some(mark) = find_input(host, session_id, &pending).await? {
        put_kv(
            host,
            NS_SESS,
            &mark_key(session_id, mark.seq),
            &mark.prefix_bytes,
        )
        .await?;
    }
    del_kv(host, NS_SESS, &key).await
}

async fn find_input<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    pending: &PendingInput,
) -> Result<Option<HandoffMark>, HostError> {
    let Some(event) = find_first_user_message(host, session_id, pending.after_seq).await? else {
        return Ok(None);
    };
    Ok(event.payload["content"]
        .as_str()
        .filter(|text| matches_prompt_content(text, pending.prompt_bytes, &pending.prompt_digest))
        .map(|_| HandoffMark {
            seq: event.seq,
            prefix_bytes: pending.prefix_bytes,
        }))
}

pub(crate) async fn mark_for_input<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    seq: u64,
    content: &str,
) -> Result<Option<usize>, HostError> {
    if !could_carry_inline(content) {
        return Ok(None);
    }
    let pending = get_kv(host, NS_SESS, &pending_key(session_id)).await;
    if let Some(bytes) = get_kv(host, NS_SESS, &mark_key(session_id, seq)).await? {
        return Ok(Some(bytes));
    }
    Ok(running_mark(host, session_id, seq, pending?)
        .await?
        .filter(|mark| mark.seq == seq)
        .map(|mark| mark.prefix_bytes))
}

async fn running_mark<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    newest_query_seq: u64,
    pending: Option<PendingInput>,
) -> Result<Option<HandoffMark>, HostError> {
    match pending {
        Some(pending) if newest_query_seq > pending.after_seq => {
            find_input(host, session_id, &pending).await
        }
        _ => Ok(None),
    }
}

pub(crate) async fn get_marks<H: Host + ?Sized>(
    host: &H,
    mut req: HandoffMarkersReq,
) -> Result<HandoffMarkersRes, HostError> {
    if req.seqs.len() > HANDOFF_MARKS_PAGE {
        return Err(HostError::new("invalid_args", "too many handoff sequences"));
    }
    if get_session_room(host, &req.session_id).await?.is_none() {
        return Err(HostError::new(
            "session_not_found",
            "session is not in a room",
        ));
    }
    req.seqs.sort_unstable();
    req.seqs.dedup();
    if req.seqs.is_empty() {
        return Ok(HandoffMarkersRes { marks: Vec::new() });
    }
    let pending = get_kv(host, NS_SESS, &pending_key(&req.session_id)).await;
    let mut marks = Vec::new();
    let mut newest_unmarked = None;
    for &seq in &req.seqs {
        match get_kv(host, NS_SESS, &mark_key(&req.session_id, seq)).await? {
            Some(prefix_bytes) => marks.push(HandoffMark { seq, prefix_bytes }),
            None => newest_unmarked = Some(seq),
        }
    }
    if let Some(seq) = newest_unmarked
        && let Some(mark) = running_mark(host, &req.session_id, seq, pending?).await?
        && req.seqs.binary_search(&mark.seq).is_ok()
        && !marks.iter().any(|known| known.seq == mark.seq)
    {
        marks.push(mark);
    }
    Ok(HandoffMarkersRes { marks })
}
