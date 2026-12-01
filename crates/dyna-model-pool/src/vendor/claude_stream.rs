use std::collections::HashMap;

use futures_util::StreamExt;
use nacho_contracts::llm::{CompleteRes, TokenUsage, ToolCall};
use serde_json::Value;

use crate::http_client::HttpStreamResponse;
use crate::stream_draft::StreamDraft;
use crate::vendor::VendorError;
use crate::vendor::claude::{
    http_to_vendor_err, parse_claude_http_error, parse_claude_json_response, parse_token_usage,
    unalias_tool_name,
};

pub(crate) async fn read_response(
    resp: HttpStreamResponse,
    model: &str,
    reverse_map: &HashMap<String, String>,
    draft: &mut StreamDraft,
) -> Result<CompleteRes, VendorError> {
    if !(200..300).contains(&resp.status) {
        let resp = resp.collect().await.map_err(http_to_vendor_err)?;
        return Err(parse_claude_http_error(model, &resp));
    }
    let is_sse = resp
        .header_ci("content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    let mut resp = resp;
    if !is_sse {
        let resp = resp.collect().await.map_err(http_to_vendor_err)?;
        return parse_claude_json_response(&resp.body, reverse_map);
    }
    let mut stream = ClaudeSseStream::new(reverse_map.clone());
    while let Some(chunk) = resp
        .body
        .next()
        .await
        .transpose()
        .map_err(http_to_vendor_err)?
    {
        let delta = stream.push_chunk(&chunk)?;
        draft.push(&delta);
        draft.tick().await;
    }
    let res = stream.finish()?;
    draft.finish().await;
    Ok(res)
}

#[cfg(test)]
pub(crate) fn parse_claude_sse_response(
    body: &[u8],
    reverse_map: &HashMap<String, String>,
) -> Result<CompleteRes, VendorError> {
    let mut stream = ClaudeSseStream::new(reverse_map.clone());
    stream.push_chunk(body)?;
    stream.finish()
}

pub(crate) struct ClaudeSseStream {
    reverse_map: HashMap<String, String>,
    acc: SseAccumulator,
    line_buf: Vec<u8>,
}

impl ClaudeSseStream {
    pub(crate) fn new(reverse_map: HashMap<String, String>) -> Self {
        Self {
            reverse_map,
            acc: SseAccumulator {
                text: String::new(),
                tool_calls: HashMap::new(),
                finish_reason: "end_turn".to_owned(),
                prompt_tokens: 0,
                completion_tokens: 0,
                stage: 0,
            },
            line_buf: Vec::new(),
        }
    }

    pub(crate) fn push_chunk(&mut self, bytes: &[u8]) -> Result<String, VendorError> {
        let before = self.acc.text.len();
        self.line_buf.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(offset) = self.line_buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + offset;
            let line = self.line_buf[start..end].to_vec();
            self.push_line(&line)?;
            start = end + 1;
        }
        self.line_buf.drain(..start);
        Ok(self.acc.text[before..].to_owned())
    }

    fn push_line(&mut self, line: &[u8]) -> Result<(), VendorError> {
        let line = std::str::from_utf8(line).map_err(|_| truncated_502("non-utf8 stream body"))?;
        let Some(data) = line.trim().strip_prefix("data:") else {
            return Ok(());
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return Ok(());
        }
        let event: Value = serde_json::from_str(payload)
            .map_err(|_| truncated_502("malformed claude stream json"))?;
        apply_sse_event(&mut self.acc, &event, &self.reverse_map)
    }

    pub(crate) fn finish(mut self) -> Result<CompleteRes, VendorError> {
        if !self.line_buf.is_empty() {
            let rest = std::mem::take(&mut self.line_buf);
            self.push_line(&rest)?;
        }
        self.acc.finish()
    }
}

struct SseAccumulator {
    text: String,
    tool_calls: HashMap<usize, (String, String, String)>,
    finish_reason: String,
    prompt_tokens: u32,
    completion_tokens: u32,
    stage: u8,
}

impl SseAccumulator {
    fn finish(self) -> Result<CompleteRes, VendorError> {
        if self.stage != 7 {
            return Err(truncated_502("upstream stream closed before message_stop"));
        }
        let mut indexed: Vec<(usize, (String, String, String))> =
            self.tool_calls.into_iter().collect();
        indexed.sort_by_key(|(idx, _)| *idx);
        let tool_calls = indexed
            .into_iter()
            .map(|(_, (id, name, arguments))| ToolCall {
                id,
                name,
                arguments: if arguments.is_empty() {
                    "{}".to_owned()
                } else {
                    arguments
                },
            })
            .collect();
        Ok(CompleteRes {
            content: self.text,
            tool_calls,
            finish_reason: self.finish_reason,
            usage: Some(TokenUsage {
                prompt_tokens: self.prompt_tokens,
                completion_tokens: self.completion_tokens,
                ..TokenUsage::default()
            }),
        })
    }
}

fn apply_sse_event(
    acc: &mut SseAccumulator,
    event: &Value,
    reverse_map: &HashMap<String, String>,
) -> Result<(), VendorError> {
    match event.get("type").and_then(Value::as_str) {
        Some("error") => Err(sse_error(event)),
        Some("message_start") => {
            let id = event
                .pointer("/message/id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = event
                .pointer("/message/model")
                .and_then(Value::as_str)
                .unwrap_or("");
            if id.trim().is_empty() || model.trim().is_empty() {
                return Err(truncated_502("message_start missing id or model"));
            }
            if let Some(u) = parse_token_usage(event.pointer("/message/usage")) {
                acc.prompt_tokens = u.prompt_tokens;
            }
            acc.stage |= 1;
            Ok(())
        }
        Some("content_block_start") => {
            handle_sse_block_start(acc, event, reverse_map);
            Ok(())
        }
        Some("content_block_delta") => {
            handle_sse_block_delta(acc, event);
            Ok(())
        }
        Some("message_delta") => {
            if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                acc.finish_reason = reason.to_owned();
            }
            if let Some(out) = event
                .pointer("/usage/output_tokens")
                .and_then(Value::as_u64)
            {
                acc.completion_tokens = u32::try_from(out).unwrap_or(u32::MAX);
            }
            acc.stage |= 2;
            Ok(())
        }
        Some("message_stop") => {
            acc.stage |= 4;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn handle_sse_block_start(
    acc: &mut SseAccumulator,
    event: &Value,
    reverse_map: &HashMap<String, String>,
) {
    let idx = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let Some(block) = event.get("content_block") else {
        return;
    };
    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
        let id = block
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let raw_name = block.get("name").and_then(Value::as_str).unwrap_or("");
        let name = unalias_tool_name(raw_name, reverse_map);
        acc.tool_calls.insert(idx, (id, name, String::new()));
    }
}

fn handle_sse_block_delta(acc: &mut SseAccumulator, event: &Value) {
    let idx = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let Some(delta) = event.get("delta") else {
        return;
    };
    match delta.get("type").and_then(Value::as_str) {
        Some("text_delta") => {
            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                acc.text.push_str(t);
            }
        }
        Some("input_json_delta") => {
            if let Some(part) = delta.get("partial_json").and_then(Value::as_str)
                && let Some(entry) = acc.tool_calls.get_mut(&idx)
            {
                entry.2.push_str(part);
            }
        }
        _ => {}
    }
}

fn sse_error(event: &Value) -> VendorError {
    let err_type = event
        .pointer("/error/type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = event
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("upstream stream error")
        .to_owned();
    let status = match err_type {
        "overloaded_error" => 529,
        "rate_limit_error" => 429,
        "api_error" => 500,
        _ => return truncated_502(&message),
    };
    VendorError::HttpStatus {
        status,
        code: err_type.to_owned(),
        message,
        retry_after_secs: None,
    }
}

fn truncated_502(message: &str) -> VendorError {
    VendorError::HttpStatus {
        status: 502,
        code: "stream_truncated".to_owned(),
        message: message.to_owned(),
        retry_after_secs: None,
    }
}
