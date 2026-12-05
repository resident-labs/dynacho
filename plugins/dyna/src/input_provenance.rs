use dyna_room::input_provenance::{
    INPUT_PROVENANCE_PAGE, InputOrigin, InputProvenance, InputProvenanceReq, InputProvenanceRes,
    InputSpan,
};
use dyna_room::types::{AttachmentRef, Surface};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;
use nacho_contracts::storage::{LogAppendReq, LogAppendRes, LogReadReq, LogReadRes};
use nacho_contracts::topics;
use serde_json::json;

use crate::handoff_log;
use crate::host::{Host, HostError, call_json, encode};
use crate::models::SteerItem;
use crate::store::get_session_room;

pub(crate) struct InitialProvenance {
    pub after_seq: u64,
    pub spans: Vec<InputSpan>,
}

pub(crate) struct ExpectedInput {
    pub after_seq: u64,
    pub prompt_bytes: usize,
    pub prompt_digest: [u8; 32],
    pub spans: Vec<InputSpan>,
}

pub(crate) fn collect_turn_items(
    items: Vec<SteerItem>,
) -> (
    String,
    Vec<InputSpan>,
    Vec<ImageAttachment>,
    Vec<AttachmentRef>,
) {
    let mut prompts = Vec::with_capacity(items.len());
    let mut spans = Vec::with_capacity(items.len());
    let mut images = Vec::new();
    let mut attachments = Vec::new();
    let mut offset = 0usize;
    for (idx, item) in items.into_iter().enumerate() {
        if idx > 0 {
            offset += 2;
        }
        let item_len = item.prompt.len();
        let span = match item.origin {
            Some(claimed) => InputSpan {
                body_start: offset + claimed.body_start,
                body_end: offset + claimed.body_end,
                origin: claimed.origin,
                surface: claimed.surface,
            },
            None => InputSpan {
                body_start: offset,
                body_end: offset + item_len,
                origin: InputOrigin::Unmarked,
                surface: Surface::Dm,
            },
        };
        spans.push(span);
        offset += item_len;
        prompts.push(item.prompt);
        images.extend(item.images);
        attachments.extend(item.attachments);
    }
    (prompts.join("\n\n"), spans, images, attachments)
}

fn provenance_stream(session_id: &str) -> String {
    format!("dyna.session.{session_id}.input_prov")
}

pub(crate) fn build_expected(
    initial: InitialProvenance,
    prefix_bytes: usize,
    final_prompt: &str,
) -> ExpectedInput {
    let spans = initial
        .spans
        .into_iter()
        .map(|mut span| {
            span.body_start += prefix_bytes;
            span.body_end += prefix_bytes;
            span
        })
        .collect();
    ExpectedInput {
        after_seq: initial.after_seq,
        prompt_bytes: final_prompt.len(),
        prompt_digest: handoff_log::prompt_digest(final_prompt),
        spans,
    }
}

pub(crate) async fn record_if_matched<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    expected: &ExpectedInput,
) {
    if expected.spans.is_empty() {
        return;
    }
    let Ok(Some(event)) =
        handoff_log::find_first_user_message(host, session_id, expected.after_seq).await
    else {
        return;
    };
    let Some(content) = event.payload["content"].as_str() else {
        return;
    };
    if !handoff_log::matches_prompt_content(content, expected.prompt_bytes, &expected.prompt_digest)
    {
        return;
    }
    let mark = InputProvenance {
        seq: event.seq,
        prompt_bytes: expected.prompt_bytes,
        spans: expected.spans.clone(),
    };
    let Ok(data) = encode(&mark) else {
        return;
    };
    let req = LogAppendReq {
        stream: provenance_stream(session_id),
        data,
    };
    if call_json::<_, _, LogAppendRes>(host, services::STORAGE, "log_append", &req)
        .await
        .is_ok()
    {
        let _ = host
            .emit(topics::UI_UPDATED, json!({ "session_id": session_id }))
            .await;
    }
}

pub(crate) async fn get_marks<H: Host + ?Sized>(
    host: &H,
    req: InputProvenanceReq,
) -> Result<InputProvenanceRes, HostError> {
    if get_session_room(host, &req.session_id).await?.is_none() {
        return Err(HostError::new(
            "session_not_found",
            "session is not in a room",
        ));
    }
    let limit = req
        .limit
        .unwrap_or(INPUT_PROVENANCE_PAGE)
        .clamp(1, INPUT_PROVENANCE_PAGE);
    let read = LogReadReq {
        stream: provenance_stream(&req.session_id),
        after_seq: req.after_mark_seq,
        limit: Some(limit),
    };
    let res: LogReadRes = call_json(host, services::STORAGE, "log_read", &read).await?;
    let mut marks = Vec::with_capacity(res.entries.len());
    let mut next_cursor = req.after_mark_seq;
    for log in res.entries {
        next_cursor = next_cursor.max(log.seq);
        if let Ok(mark) = serde_json::from_value::<InputProvenance>(log.data) {
            marks.push(mark);
        }
    }
    Ok(InputProvenanceRes { marks, next_cursor })
}
