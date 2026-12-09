use std::collections::{BTreeMap, HashSet};

use futures_util::StreamExt;
use nacho_contracts::llm::{CompleteRes, TokenUsage, ToolCall};
use serde_json::{Value, json};

use crate::line_buffer::LineBuffer;
use crate::stop_watch::StopWatch;
use crate::store::AccountRecord;
use crate::stream_draft::StreamDraft;
use crate::vendor::VendorError;
use crate::vendor::codex::{
    CODEX_STREAM_TRUNCATED_CODE, CodexHttpStreamResponse, classify_codex_http_error,
    has_string_quota_marker, lower_trimmed_str, non_empty_str,
};

pub(crate) async fn read_response(
    resp: CodexHttpStreamResponse,
    account: &AccountRecord,
    now_secs: i64,
    draft: &mut StreamDraft,
    stop: &mut StopWatch<'_>,
) -> Result<CompleteRes, StreamFailure> {
    let CodexHttpStreamResponse {
        headers, mut body, ..
    } = resp;
    let mut stream = CodexSseStream::new(account, &headers, now_secs);
    loop {
        let Some(next) = stop.wait(body.next(), draft).await else {
            drop(body);
            draft.finish().await;
            return Ok(stopped_response(draft));
        };
        let Some(chunk) = next.transpose().map_err(StreamFailure::not_retryable)? else {
            break;
        };
        let delta = match stream.push_chunk(&chunk) {
            Ok(delta) => delta,
            Err(err) => return Err(stream.failure(err)),
        };
        draft.push(&delta);
        draft.tick().await;
        if stream.acc.result.is_some() {
            break;
        }
    }
    drop(body);
    let res = stream.finish()?;
    draft.finish().await;
    Ok(res)
}

#[derive(Debug)]
pub(crate) struct StreamFailure {
    pub(crate) err: VendorError,
    pub(crate) before_output: bool,
    pub(crate) transient: bool,
}

impl StreamFailure {
    pub(super) fn not_retryable(err: VendorError) -> Self {
        Self {
            err,
            before_output: false,
            transient: false,
        }
    }
}

pub(super) fn stopped_response(draft: &StreamDraft) -> CompleteRes {
    CompleteRes {
        content: draft.text().to_owned(),
        tool_calls: Vec::new(),
        finish_reason: "stop".to_owned(),
        usage: None,
    }
}

pub(crate) struct CodexSseStream<'a> {
    acc: SseAccumulator,
    line_buf: LineBuffer,
    account: &'a AccountRecord,
    headers: &'a [(String, String)],
    now_secs: i64,
}

impl<'a> CodexSseStream<'a> {
    pub(crate) fn new(
        account: &'a AccountRecord,
        headers: &'a [(String, String)],
        now_secs: i64,
    ) -> Self {
        Self {
            acc: SseAccumulator::default(),
            line_buf: LineBuffer::default(),
            account,
            headers,
            now_secs,
        }
    }

    pub(crate) fn push_chunk(&mut self, bytes: &[u8]) -> Result<String, VendorError> {
        self.line_buf.push(bytes, None, |line| {
            push_line(
                line,
                &mut self.acc,
                self.account,
                self.headers,
                self.now_secs,
            )
        })?;
        Ok(std::mem::take(&mut self.acc.chunk_text))
    }

    fn has_output_activity(&self) -> bool {
        matches!(self.acc.output_activity, OutputActivity::Started)
            || self.acc.saw_output_delta
            || self.acc.saw_terminal
            || self.acc.result.is_some()
            || !self.acc.text_parts.is_empty()
            || !self.acc.chunk_text.is_empty()
            || !self.acc.tool_calls_by_index.is_empty()
    }

    fn failure(&self, err: VendorError) -> StreamFailure {
        StreamFailure {
            err,
            before_output: !self.has_output_activity(),
            transient: matches!(self.acc.transient, TransientEvidence::Found),
        }
    }

    pub(super) fn finish(mut self) -> Result<CompleteRes, StreamFailure> {
        let rest = self.line_buf.take_pending(None);
        if !rest.is_empty() {
            push_line(
                &rest,
                &mut self.acc,
                self.account,
                self.headers,
                self.now_secs,
            )
            .map_err(|err| self.failure(err))?;
        }
        if let Some(res) = self.acc.result.take() {
            return Ok(res);
        }
        if self.acc.saw_terminal {
            return Err(StreamFailure::not_retryable(truncated_stream_error(
                "upstream stream ended without terminal response payload",
            )));
        }
        Err(StreamFailure::not_retryable(missing_terminal_response()))
    }
}

fn push_line(
    line: &[u8],
    acc: &mut SseAccumulator,
    account: &AccountRecord,
    headers: &[(String, String)],
    now_secs: i64,
) -> Result<(), VendorError> {
    if acc.result.is_some() {
        return Ok(());
    }
    let line = std::str::from_utf8(line)
        .map_err(|_| truncated_stream_error("invalid UTF-8 SSE stream"))?;
    let line = line.trim_end_matches('\r');
    let Some(rest) = line.strip_prefix("data:") else {
        return Ok(());
    };
    let data = rest.trim();
    if data == "[DONE]" {
        return Err(missing_terminal_response());
    }
    if data.is_empty() {
        return Ok(());
    }
    let event: Value = serde_json::from_str(data)
        .map_err(|_| truncated_stream_error("malformed SSE frame from upstream"))?;
    process_sse_event(&event, acc, account, headers, now_secs)
}

#[derive(Default)]
enum OutputActivity {
    #[default]
    None,
    Started,
}

#[derive(Default)]
enum TransientEvidence {
    #[default]
    None,
    Found,
}

#[derive(Default)]
struct SseAccumulator {
    text_parts: Vec<String>,
    chunk_text: String,
    result: Option<CompleteRes>,
    streamed_text_items: HashSet<String>,
    tool_calls_by_index: BTreeMap<usize, ToolCall>,
    tool_index_by_item_id: BTreeMap<String, usize>,
    finalized_tool_args: BTreeMap<usize, String>,
    output_items_by_index: BTreeMap<usize, Value>,
    output_items_fallback: Vec<Value>,
    saw_output_delta: bool,
    output_activity: OutputActivity,
    transient: TransientEvidence,
    saw_terminal: bool,
}

#[cfg(test)]
pub(crate) fn parse_codex_sse_response(
    body: &[u8],
    account: &AccountRecord,
    now_secs: i64,
) -> Result<CompleteRes, VendorError> {
    let mut stream = CodexSseStream::new(account, &[], now_secs);
    stream.push_chunk(body)?;
    stream.finish().map_err(|failure| failure.err)
}

fn process_sse_event(
    event: &Value,
    acc: &mut SseAccumulator,
    account: &AccountRecord,
    headers: &[(String, String)],
    now_secs: i64,
) -> Result<(), VendorError> {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    mark_output_activity(event_type, acc);
    match event_type {
        "error" | "response.failed" => Err(classify_sse_terminal_error(
            event, acc, account, headers, now_secs,
        )),
        "response.output_text.delta" => handle_output_text_delta(event, acc),
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if non_empty_str(event.get("delta")).is_some() {
                acc.saw_output_delta = true;
            }
            Ok(())
        }
        "response.output_item.added" => {
            handle_output_item_added(event, acc);
            Ok(())
        }
        "response.function_call_arguments.delta" => {
            handle_function_call_args_delta(event, acc);
            Ok(())
        }
        "response.function_call_arguments.done" => {
            handle_function_call_args_done(event, acc);
            Ok(())
        }
        "response.output_item.done" => {
            handle_output_item_done(event, acc);
            Ok(())
        }
        "response.cancelled" => Err(cancelled_response()),
        "response.completed" | "response.done" | "response.incomplete" => {
            let event_type = if event_type == "response.done" {
                match event.pointer("/response/status").and_then(Value::as_str) {
                    Some("failed") => {
                        return Err(classify_sse_terminal_error(
                            event, acc, account, headers, now_secs,
                        ));
                    }
                    Some("cancelled") => return Err(cancelled_response()),
                    Some("incomplete") => "response.incomplete",
                    _ => event_type,
                }
            } else {
                event_type
            };
            acc.saw_terminal = true;
            acc.result = Some(finalize_terminal_event(event, event_type, acc)?);
            Ok(())
        }
        _ => Ok(()),
    }
}

fn mark_output_activity(event_type: &str, acc: &mut SseAccumulator) {
    if [
        "response.output_",
        "response.reasoning",
        "response.function_call",
        "response.content_part",
        "response.refusal",
        "response.custom_tool_call",
    ]
    .iter()
    .any(|prefix| event_type.starts_with(prefix))
    {
        acc.output_activity = OutputActivity::Started;
    }
}

fn handle_output_text_delta(event: &Value, acc: &mut SseAccumulator) -> Result<(), VendorError> {
    let Some(delta) = event.get("delta").and_then(Value::as_str) else {
        return Ok(());
    };
    if delta.is_empty() {
        return Ok(());
    }
    acc.saw_output_delta = true;
    acc.text_parts.push(delta.to_owned());
    acc.chunk_text.push_str(delta);
    if let Some(key) = item_key_from_event(event) {
        acc.streamed_text_items.insert(key);
    }
    Ok(())
}

fn handle_output_item_added(event: &Value, acc: &mut SseAccumulator) {
    let Some(item) = event.get("item") else {
        return;
    };
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return;
    }
    let idx = event_output_index(event, acc.tool_calls_by_index.len());
    let call_id = non_empty_str(item.get("call_id"))
        .or_else(|| non_empty_str(item.get("id")))
        .unwrap_or("")
        .to_owned();
    let name = non_empty_str(item.get("name")).unwrap_or("").to_owned();
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if let Some(item_id) = non_empty_str(item.get("id")) {
        acc.tool_index_by_item_id.insert(item_id.to_owned(), idx);
    }
    acc.finalized_tool_args.remove(&idx);
    acc.tool_calls_by_index.insert(
        idx,
        ToolCall {
            id: call_id,
            name,
            arguments,
        },
    );
}

fn handle_function_call_args_delta(event: &Value, acc: &mut SseAccumulator) {
    let Some(delta) = event.get("delta").and_then(Value::as_str) else {
        return;
    };
    if delta.is_empty() {
        return;
    }
    acc.saw_output_delta = true;
    let idx = resolve_tool_index(event, acc);
    let entry = acc
        .tool_calls_by_index
        .entry(idx)
        .or_insert_with(|| ToolCall {
            id: non_empty_str(event.get("call_id"))
                .or_else(|| non_empty_str(event.get("item_id")))
                .unwrap_or("")
                .to_owned(),
            name: non_empty_str(event.get("name")).unwrap_or("").to_owned(),
            arguments: String::new(),
        });
    entry.arguments.push_str(delta);
}

fn handle_function_call_args_done(event: &Value, acc: &mut SseAccumulator) {
    let Some(args) = event.get("arguments").and_then(Value::as_str) else {
        return;
    };
    let idx = resolve_tool_index(event, acc);
    if let Some(entry) = acc.tool_calls_by_index.get_mut(&idx) {
        entry.arguments = args.to_owned();
        if let Some(item_id) = non_empty_str(event.get("item_id"))
            && acc.tool_index_by_item_id.get(item_id) == Some(&idx)
            && !args.is_empty()
        {
            acc.finalized_tool_args.insert(idx, args.to_owned());
        } else {
            acc.finalized_tool_args.remove(&idx);
        }
    }
}

fn handle_output_item_done(event: &Value, acc: &mut SseAccumulator) {
    let Some(item) = event.get("item") else {
        return;
    };
    if !item.is_object() {
        return;
    }
    if let Some(idx) = event.get("output_index").and_then(Value::as_u64) {
        let idx = usize::try_from(idx).unwrap_or(usize::MAX);
        acc.output_items_by_index.insert(idx, item.clone());
    } else {
        acc.output_items_fallback.push(item.clone());
    }
}

fn finalize_terminal_event(
    event: &Value,
    event_type: &str,
    acc: &SseAccumulator,
) -> Result<CompleteRes, VendorError> {
    let response = event.get("response").unwrap_or(event);
    let items = collect_completed_output_items(response, acc);
    if event_type == "response.incomplete"
        && items.is_empty()
        && !acc.saw_output_delta
        && acc.text_parts.is_empty()
        && acc.tool_calls_by_index.is_empty()
    {
        return Err(truncated_stream_error(
            "upstream returned empty incomplete response",
        ));
    }
    let content = assemble_final_content(&items, acc);
    let recover_args = event_type != "response.incomplete"
        && status_allows_argument_recovery(response);
    let tool_calls = assemble_final_tool_calls(&items, acc, recover_args);
    let finish_reason = resolve_finish_reason(event_type, response, !tool_calls.is_empty());
    if finish_reason == "length" && content.is_empty() {
        return Err(truncated_stream_error(
            "upstream returned empty incomplete response",
        ));
    }
    let usage = parse_response_usage(response);
    Ok(CompleteRes {
        content,
        tool_calls,
        finish_reason,
        usage,
    })
}

fn collect_completed_output_items(response: &Value, acc: &SseAccumulator) -> Vec<Value> {
    if let Some(arr) = response.get("output").and_then(Value::as_array)
        && !arr.is_empty()
    {
        return arr.clone();
    }
    let mut items: Vec<Value> = acc.output_items_by_index.values().cloned().collect();
    items.extend(acc.output_items_fallback.iter().cloned());
    items
}

fn assemble_final_content(items: &[Value], acc: &SseAccumulator) -> String {
    let mut out = acc.text_parts.concat();
    for (idx, item) in items.iter().enumerate() {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let item_id = non_empty_str(item.get("id"));
        let already_streamed = item_id.is_some_and(|id| acc.streamed_text_items.contains(id))
            || acc.streamed_text_items.contains(&format!("idx:{idx}"));
        if already_streamed {
            continue;
        }
        if let Some(parts) = item.get("content").and_then(Value::as_array) {
            for part in parts {
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("output_text" | "text")
                ) && let Some(t) = part.get("text").and_then(Value::as_str)
                {
                    out.push_str(t);
                }
            }
        }
    }
    if out.is_empty() {
        for item in items {
            if item.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("refusal")
                        && let Some(text) = part.get("refusal").and_then(Value::as_str)
                    {
                        out.push_str(text);
                    }
                }
            }
        }
    }
    out
}

fn status_allows_argument_recovery(value: &Value) -> bool {
    value.get("status").is_none()
        || value.get("status").and_then(Value::as_str) == Some("completed")
}

fn assemble_final_tool_calls(
    items: &[Value],
    acc: &SseAccumulator,
    recover_args: bool,
) -> Vec<ToolCall> {
    let mut terminal_call_ids = HashSet::new();
    let mut duplicate_call_ids = HashSet::new();
    if recover_args {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("function_call")
                && let Some(id) = non_empty_str(item.get("call_id"))
                && !terminal_call_ids.insert(id)
            {
                duplicate_call_ids.insert(id);
            }
        }
    }
    let mut from_items = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let id = non_empty_str(item.get("call_id"))
            .or_else(|| non_empty_str(item.get("id")))
            .unwrap_or("")
            .to_owned();
        let name = non_empty_str(item.get("name")).unwrap_or("").to_owned();
        let arguments = match item.get("arguments") {
            Some(args) => args.as_str(),
            None if recover_args && status_allows_argument_recovery(item) => {
                non_empty_str(item.get("call_id"))
                    .filter(|id| !duplicate_call_ids.contains(id))
                    .and_then(|id| finalized_arguments_for_call(acc, id, &name, item))
            }
            None => None,
        }
        .unwrap_or("")
        .to_owned();
        from_items.push(ToolCall {
            id,
            name,
            arguments,
        });
    }
    if !from_items.is_empty() {
        return from_items;
    }
    acc.tool_calls_by_index.values().cloned().collect()
}

fn finalized_arguments_for_call<'a>(
    acc: &'a SseAccumulator,
    id: &str,
    name: &str,
    item: &Value,
) -> Option<&'a str> {
    let mut calls = acc
        .tool_calls_by_index
        .iter()
        .filter(|(_, call)| call.id == id);
    let (idx, call) = calls.next()?;
    if calls.next().is_some() || acc.tool_index_by_item_id.contains_key(id) || call.name != name {
        return None;
    }
    let mut item_ids = acc
        .tool_index_by_item_id
        .iter()
        .filter(|(_, index)| *index == idx);
    let (item_id, _) = item_ids.next()?;
    if item_ids.next().is_some()
        || non_empty_str(item.get("id")).is_some_and(|id| id != item_id)
    {
        return None;
    }
    acc.finalized_tool_args.get(idx).map(String::as_str)
}

fn parse_response_usage(response: &Value) -> Option<TokenUsage> {
    let usage = response.get("usage")?;
    let input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let output = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64);
    if input.is_none() && output.is_none() {
        return None;
    }
    let cached = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64);
    Some(TokenUsage {
        prompt_tokens: u32::try_from(input.unwrap_or(0)).unwrap_or(u32::MAX),
        completion_tokens: u32::try_from(output.unwrap_or(0)).unwrap_or(u32::MAX),
        cache_read: u32::try_from(cached.unwrap_or(0)).unwrap_or(u32::MAX),
        ..TokenUsage::default()
    })
}

fn resolve_finish_reason(event_type: &str, response: &Value, has_tools: bool) -> String {
    if has_tools {
        return "tool_calls".to_owned();
    }
    if event_type == "response.incomplete" {
        let reason = response
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return match reason {
            "max_output_tokens" => "length".to_owned(),
            "content_filter" => "content_filter".to_owned(),
            _ => "incomplete".to_owned(),
        };
    }
    "stop".to_owned()
}

fn item_key_from_event(event: &Value) -> Option<String> {
    if let Some(id) = non_empty_str(event.get("item_id")) {
        return Some(id.to_owned());
    }
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .map(|i| format!("idx:{i}"))
}

fn event_output_index(event: &Value, fallback: usize) -> usize {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(fallback)
}

fn resolve_tool_index(event: &Value, acc: &SseAccumulator) -> usize {
    if let Some(idx) = event
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
    {
        return idx;
    }
    if let Some(item_id) = non_empty_str(event.get("item_id"))
        && let Some(&idx) = acc.tool_index_by_item_id.get(item_id)
    {
        return idx;
    }
    acc.tool_calls_by_index.len()
}

fn cancelled_response() -> VendorError {
    truncated_stream_error("upstream cancelled the response")
}

fn missing_terminal_response() -> VendorError {
    truncated_stream_error("upstream stream closed before response.completed")
}

fn truncated_stream_error(message: &str) -> VendorError {
    VendorError::HttpStatus {
        status: 502,
        code: CODEX_STREAM_TRUNCATED_CODE.to_owned(),
        message: message.to_owned(),
        retry_after_secs: None,
    }
}

fn classify_sse_terminal_error(
    event: &Value,
    acc: &mut SseAccumulator,
    account: &AccountRecord,
    headers: &[(String, String)],
    now_secs: i64,
) -> VendorError {
    let envelope = event
        .get("response")
        .filter(|response| response.get("error").is_some_and(|error| !error.is_null()))
        .unwrap_or(event);
    let err_obj = envelope
        .get("error")
        .filter(|error| !error.is_null())
        .unwrap_or(event);
    let status = resolve_terminal_error_status(err_obj, envelope, event);
    let mut wrapped = json!({ "error": err_obj });
    if has_string_quota_marker(envelope) {
        for key in ["resets_at", "resets_in_seconds"] {
            if let Some(reset) = envelope.get(key) {
                wrapped[key] = reset.clone();
            }
        }
    }
    let body = serde_json::to_vec(&wrapped).unwrap_or_default();
    if is_known_transient_terminal_error(event, envelope, err_obj, status) {
        acc.transient = TransientEvidence::Found;
    }
    classify_codex_http_error(status, headers, &body, account, now_secs)
}

fn is_known_transient_terminal_error(
    event: &Value,
    envelope: &Value,
    err_obj: &Value,
    status: u16,
) -> bool {
    if !(500..=599).contains(&status) {
        return false;
    }
    let signals: Vec<String> = [
        Some(err_obj),
        err_obj.get("type"),
        err_obj.get("code"),
        envelope.get("code"),
        event.get("code"),
    ]
    .into_iter()
    .map(lower_trimmed_str)
    .filter(|signal| !signal.is_empty())
    .collect();
    if signals.is_empty() {
        return explicit_terminal_error_status(err_obj, envelope, event).is_some();
    }
    signals
        .iter()
        .all(|signal| matches!(signal.as_str(), "server_error" | "internal_server_error"))
}

fn explicit_terminal_error_status(err_obj: &Value, envelope: &Value, event: &Value) -> Option<u16> {
    for source in [err_obj, envelope, event] {
        for key in ["status_code", "status"] {
            if let Some(code) = source.get(key).and_then(Value::as_u64)
                && (400..=599).contains(&code)
                && let Ok(status) = u16::try_from(code)
            {
                return Some(status);
            }
        }
    }
    None
}

fn resolve_terminal_error_status(err_obj: &Value, envelope: &Value, event: &Value) -> u16 {
    if let Some(status) = explicit_terminal_error_status(err_obj, envelope, event) {
        return status;
    }
    let err_type = lower_trimmed_str(err_obj.get("type"));
    let err_code = if non_empty_str(envelope.get("code")).is_none()
        && non_empty_str(event.get("code")).is_none()
        && non_empty_str(Some(err_obj))
            .is_some_and(|code| code.eq_ignore_ascii_case("rate_limit_exceeded"))
    {
        "rate_limit_exceeded".to_owned()
    } else {
        lower_trimmed_str(err_obj.get("code"))
    };
    match (err_type.as_str(), err_code.as_str()) {
        (_, "cyber_policy") => 400,
        ("not_found_error", _) | (_, "not_found" | "model_not_found") => 404,
        ("authentication_error", _) | (_, "invalid_api_key" | "unauthorized") => 401,
        ("permission_error", _) | (_, "forbidden" | "permission_denied") => 403,
        ("rate_limit_error" | "usage_limit_reached", _) | (_, "rate_limit_exceeded") => 429,
        ("invalid_request_error" | "bad_request_error", _) => 400,
        _ => 502,
    }
}
