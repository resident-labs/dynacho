use dyna_handoff::{
    AttachmentKind, BudgetInput, HistoryItem, handoff_budget, render_history, select_history,
};
use dyna_room::handoff::compose_inline;
use nacho_contracts::agent::RunTurnReq;

use crate::history::{read_all_after, visible_kind, visible_text};
use crate::host::{Host, HostError};

pub(crate) struct InlineContext {
    pub tail_seq: u64,
    pub prompt: String,
    pub prefix_bytes: usize,
}

pub(crate) async fn select<H: Host + ?Sized>(
    host: &H,
    request: &RunTurnReq,
    after_boundary: u64,
    reason: Option<&str>,
) -> Result<Option<InlineContext>, HostError> {
    let events = read_all_after(host, &request.session_id, after_boundary).await?;
    let tail_seq = events.last().map_or(after_boundary, |event| event.seq);
    let mut projected = Vec::new();
    for event in &events {
        if let Some(kind) = visible_kind(event) {
            let text = visible_text(host, &request.session_id, event, kind).await?;
            projected.push((event.seq, kind, text));
        }
    }
    let history: Vec<_> = projected
        .iter()
        .map(|(seq, kind, text)| HistoryItem {
            seq: *seq,
            kind: *kind,
            text,
        })
        .collect();
    let reason = reason.map(|reason| format!("Reason: {reason}\n"));
    let budget = handoff_budget(BudgetInput {
        token_cap: None,
        user_text: &request.prompt,
        attachments: &attachments(request),
        model_context_window: request.context_window.map(u64::from),
        native_context_estimate: 0,
        usage: None,
    })
    .saturating_sub(reason.as_ref().map_or(0, |line| line.len() + 1));
    let selected = select_history(&history, None, budget)
        .map_err(|error| HostError::new("context_handoff_budget", error.to_string()))?;
    Ok(selected.map(|selection| {
        let mut history = render_history(&selection);
        if let Some(reason) = reason
            && let Some(line_end) = history.find('\n')
        {
            history.insert_str(line_end + 1, &reason);
        }
        let (prompt, prefix_bytes) = compose_inline(&history, &request.prompt);
        InlineContext {
            tail_seq,
            prompt,
            prefix_bytes,
        }
    }))
}

fn attachments(request: &RunTurnReq) -> Vec<AttachmentKind> {
    let mut kinds = vec![AttachmentKind::Image; request.images.len()];
    kinds.extend(request.attachments.iter().map(|attachment| {
        if attachment.mime_type.starts_with("image/") {
            AttachmentKind::Image
        } else {
            AttachmentKind::Other
        }
    }));
    kinds
}
