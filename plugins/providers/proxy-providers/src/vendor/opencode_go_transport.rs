use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use llm::fault::Fault;
use llm::transport::Transport;
use nacho_contracts::http::{
    HttpRequest as CodecRequest, HttpResponse as CodecResponse, HttpStreamReq, SseDeltaExtractor,
};
use serde_json::Value;

use crate::context_cell::ContextCell;
use crate::http_client::{
    DEFAULT_MAX_BODY_BYTES, HttpClientError, HttpMethod, HttpRequest, HttpResponse,
    HttpStreamResponse, HttpTransport, OrderedHeaders, RedirectMode,
};
use crate::line_buffer::LineBuffer;
use crate::stop_watch::StopWatch;
use crate::stream_draft::StreamDraft;
use crate::vendor::VendorError;

const RATE_LIMITED_WITH_HINT: &str = "pool_http_429";
const MAX_RETRY_AFTER_SECS: u64 = 600;

pub(super) struct CodecTransport {
    http: Arc<dyn HttpTransport>,
    ctx: ContextCell,
    cancelled: Mutex<Option<String>>,
}

impl CodecTransport {
    pub(super) fn new(http: Arc<dyn HttpTransport>, ctx: ContextCell) -> Self {
        Self {
            http,
            ctx,
            cancelled: Mutex::default(),
        }
    }

    pub(super) fn into_cancelled(self) -> Option<String> {
        self.cancelled
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
    }

    async fn read_stream(
        &self,
        request: &HttpStreamReq,
        session: Option<&str>,
        draft: &mut StreamDraft,
    ) -> Result<Option<CodecResponse>, Fault> {
        let mut stop = StopWatch::new(self.ctx.get().zip(session));
        let opening = self.http.send_stream(post(
            &request.url,
            &request.headers,
            request.body.as_deref(),
        ));
        let Some(resp) = stop.wait(opening, draft).await else {
            return Ok(None);
        };
        Self::read_stream_body(resp.map_err(transport_fault)?, request, draft, &mut stop).await
    }

    async fn read_stream_body(
        mut resp: HttpStreamResponse,
        request: &HttpStreamReq,
        draft: &mut StreamDraft,
        stop: &mut StopWatch<'_>,
    ) -> Result<Option<CodecResponse>, Fault> {
        if !(200..300).contains(&resp.status) {
            return failed_response(resp).map(Some);
        }
        let extractor = request.delta_extractor.as_ref();
        let protocol = request.protocol.as_str();
        let has_end_marker = matches!(protocol, llm::openai::PROTOCOL | llm::anthropic::PROVIDER);
        let mut gemini = (protocol == llm::gemini::PROVIDER).then(GeminiStreamCheck::default);
        let mut done = false;
        let mut line_end = 0;
        let mut body = Vec::new();
        let mut lines = LineBuffer::default();
        loop {
            let Some(next) = stop.wait(resp.body.next(), draft).await else {
                return Ok(None);
            };
            let Some(chunk) = next.transpose().map_err(transport_fault)? else {
                break;
            };
            if has_end_marker || extractor.is_some() || gemini.is_some() {
                lines.push(&chunk, Some(&mut body), |line| -> Result<(), Fault> {
                    if done {
                        return Ok(());
                    }
                    if let Some(check) = &mut gemini {
                        check.line(line, line_end)?;
                    }
                    line_end += line.len() + 1;
                    done = has_end_marker && check_end_marker(protocol, line)?;
                    if let Some(extractor) = extractor {
                        extract_text(extractor, line, draft)?;
                    }
                    Ok(())
                })?;
                if done {
                    body.truncate(line_end);
                    break;
                }
                if extractor.is_some() {
                    draft.tick().await;
                }
            } else {
                body.extend_from_slice(&chunk);
            }
        }
        if !done {
            let pending = lines.take_pending(Some(&mut body));
            check_end_marker(protocol, &pending)?;
            if let Some(check) = &mut gemini {
                check.line(&pending, line_end)?;
            }
            if let Some(extractor) = extractor {
                extract_text(extractor, &pending, draft)?;
            }
            if let Some(check) = &gemini {
                check.finish(&body)?;
            }
        }
        stream_response(resp.status, resp.headers, body, protocol, !done && has_end_marker).map(Some)
    }
}

impl Transport for CodecTransport {
    async fn request(&self, request: &CodecRequest) -> Result<CodecResponse, Fault> {
        let resp = self
            .http
            .send_stream(post(
                &request.url,
                &request.headers,
                request.body.as_deref(),
            ))
            .await
            .map_err(transport_fault)?;
        if !(200..300).contains(&resp.status) {
            return failed_response(resp);
        }
        codec_response(resp.collect().await.map_err(transport_fault)?)
    }

    async fn request_stream(&self, request: &HttpStreamReq) -> Result<CodecResponse, Fault> {
        let session_id = request.session_id.trim();
        let session = (!session_id.is_empty()).then_some(session_id);
        let mut draft = StreamDraft::new(&self.ctx, session);
        let response = self.read_stream(request, session, &mut draft).await;
        draft.finish().await;
        let Some(response) = response? else {
            *self.cancelled.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(draft.text().to_owned());
            return Err(Fault::new("pool_stopped", "OpenCode Go completion stopped"));
        };
        Ok(response)
    }

    async fn call(&self, _service: &str, _method: &str, _input: &Value) -> Result<Value, Fault> {
        Err(Fault::new(
            "unsupported",
            "OpenCode Go codec service calls are unsupported",
        ))
    }
}

fn stream_response(
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    protocol: &str,
    check_end: bool,
) -> Result<CodecResponse, Fault> {
    let response = codec_response(HttpResponse {
        status,
        headers,
        body,
    })?;
    if (matches!(protocol, llm::openai::PROTOCOL | llm::anthropic::PROVIDER)
        && has_bare_json_error(&response.body))
        || (check_end && stream_is_incomplete(protocol, &response.body))
    {
        return Err(incomplete_stream());
    }
    Ok(response)
}

fn stream_is_incomplete(protocol: &str, body: &str) -> bool {
    let mut data = body.lines().filter_map(sse_data).peekable();
    data.peek().is_some() && !data.any(|frame| has_terminal_signal(protocol, frame))
}

#[derive(Default)]
struct GeminiStreamCheck {
    saw_candidate: bool,
    saw_finish: bool,
    bare_start: Option<usize>,
}

impl GeminiStreamCheck {
    fn line(&mut self, line: &[u8], offset: usize) -> Result<(), Fault> {
        let line = std::str::from_utf8(line).map_err(|_| invalid_utf8())?;
        let Some(data) = sse_data(line) else {
            let bare = line.trim_start();
            if self.bare_start.is_none() && bare.starts_with(['{', '[']) {
                if bare.starts_with('{')
                    && serde_json::from_str::<Value>(line)
                        .is_ok_and(|chunk| json_error_envelope(&chunk))
                {
                    return Err(incomplete_stream());
                }
                self.bare_start = Some(offset);
            }
            return Ok(());
        };
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        if json_error_envelope(&chunk) {
            return Err(incomplete_stream());
        }
        let Some(candidate) = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
            .filter(|candidate| candidate.is_object())
        else {
            return Ok(());
        };
        self.saw_candidate = true;
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            let reason = reason.trim();
            if !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED" {
                self.saw_finish = true;
            }
        }
        Ok(())
    }

    fn finish(&self, body: &[u8]) -> Result<(), Fault> {
        if let Some(start) = self.bare_start
            && body[start..].trim_ascii_start().starts_with(b"{")
            && starts_with_json_error(&body[start..])
        {
            return Err(incomplete_stream());
        }
        if self.saw_candidate && !self.saw_finish {
            return Err(incomplete_stream());
        }
        Ok(())
    }
}

fn incomplete_stream() -> Fault {
    Fault::new("pool_incomplete_stream", "")
}

fn has_bare_json_error(body: &str) -> bool {
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        if line.trim_start().starts_with('{') {
            return starts_with_json_error(&body.as_bytes()[offset..]);
        }
        offset += line.len();
    }
    false
}

fn starts_with_json_error(body: &[u8]) -> bool {
    serde_json::Deserializer::from_slice(body)
        .into_iter::<Value>()
        .next()
        .is_some_and(|chunk| chunk.is_ok_and(|chunk| json_error_envelope(&chunk)))
}

fn json_error_envelope(chunk: &Value) -> bool {
    chunk.get("error").is_some_and(Value::is_object)
}

fn has_terminal_signal(protocol: &str, data: &str) -> bool {
    match protocol {
        llm::openai::PROTOCOL if data == "[DONE]" => true,
        llm::openai::PROTOCOL => serde_json::from_str::<Value>(data).is_ok_and(|chunk| {
            chunk
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first())
                .and_then(|choice| choice.get("finish_reason"))
                .and_then(Value::as_str)
                .is_some_and(|reason| !reason.trim().is_empty())
        }),
        llm::anthropic::PROVIDER => serde_json::from_str::<Value>(data).is_ok_and(|event| {
            match event.get("type").and_then(Value::as_str) {
                Some("message_stop") => true,
                Some("message_delta") => event
                    .pointer("/delta/stop_reason")
                    .and_then(Value::as_str)
                    .is_some_and(|reason| !reason.trim().is_empty()),
                _ => false,
            }
        }),
        _ => false,
    }
}

fn check_end_marker(protocol: &str, line: &[u8]) -> Result<bool, Fault> {
    let Some(data) = std::str::from_utf8(line).ok().and_then(sse_data) else {
        return Ok(false);
    };
    match protocol {
        llm::openai::PROTOCOL if data == "[DONE]" => Ok(true),
        llm::openai::PROTOCOL
            if (data.contains("error") || data.contains('\\'))
                && serde_json::from_str::<Value>(data)
                    .is_ok_and(|chunk| json_error_envelope(&chunk)) =>
        {
            Err(incomplete_stream())
        }
        llm::anthropic::PROVIDER
            if data.contains("message_stop") || data.contains("error") || data.contains('\\') =>
        {
            let event = serde_json::from_str::<Value>(data).ok();
            match event
                .as_ref()
                .and_then(|event| event.get("type"))
                .and_then(Value::as_str)
            {
                Some("error") => Err(incomplete_stream()),
                Some("message_stop") => Ok(true),
                _ => Ok(false),
            }
        }
        _ => Ok(false),
    }
}

fn sse_data(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix("data:").map(str::trim)
}

fn extract_text(
    extractor: &SseDeltaExtractor,
    line: &[u8],
    draft: &mut StreamDraft,
) -> Result<(), Fault> {
    let line = std::str::from_utf8(line).map_err(|_| invalid_utf8())?;
    if let Some(delta) = extractor.extract_line(line) {
        draft.push(&delta);
    }
    Ok(())
}

fn post(url: &str, headers: &BTreeMap<String, String>, body: Option<&str>) -> HttpRequest {
    let mut ordered = OrderedHeaders::new();
    for (name, value) in headers {
        ordered.push(name.clone(), value.clone());
    }
    HttpRequest {
        method: HttpMethod::Post,
        url: url.to_owned(),
        headers: ordered,
        body: body.unwrap_or_default().as_bytes().to_vec(),
        redirect: RedirectMode::None,
        max_body_bytes: DEFAULT_MAX_BODY_BYTES,
    }
}

fn codec_response(resp: HttpResponse) -> Result<CodecResponse, Fault> {
    if resp.status == 429
        && let Some(secs) = resp.retry_after_secs()
    {
        return Err(Fault::new(
            RATE_LIMITED_WITH_HINT,
            secs.min(MAX_RETRY_AFTER_SECS).to_string(),
        ));
    }
    let body = if (200..300).contains(&resp.status) {
        String::from_utf8(resp.body).map_err(|_| invalid_utf8())?
    } else {
        String::new()
    };
    Ok(CodecResponse {
        status: resp.status,
        headers: resp.headers.into_iter().collect(),
        body,
    })
}

fn failed_response(resp: HttpStreamResponse) -> Result<CodecResponse, Fault> {
    codec_response(HttpResponse {
        status: resp.status,
        headers: resp.headers,
        body: Vec::new(),
    })
}

fn invalid_utf8() -> Fault {
    Fault::new("pool_invalid_utf8", "")
}

fn transport_fault(err: HttpClientError) -> Fault {
    match err {
        HttpClientError::BodyTooLarge(_) => Fault::new("pool_body_too_large", ""),
        _ => Fault::new("pool_transport", ""),
    }
}

pub(super) fn codec_to_vendor_err(fault: Fault) -> VendorError {
    let code = fault.code;
    let (status, retry_after_secs) = if code == RATE_LIMITED_WITH_HINT {
        (Some(429), fault.message.parse().ok())
    } else {
        (
            code.strip_prefix("http_").and_then(|raw| raw.parse().ok()),
            None,
        )
    };
    if let Some(status) = status {
        return VendorError::HttpStatus {
            status,
            code: format!("http_{status}"),
            message: format!("OpenCode Go returned HTTP {status}"),
            retry_after_secs,
        };
    }
    let message = match code.as_str() {
        "pool_transport" => "OpenCode Go HTTP request failed",
        "pool_body_too_large" => "OpenCode Go response exceeded the size limit",
        "pool_invalid_utf8" => "OpenCode Go returned invalid UTF-8",
        _ => "OpenCode Go returned an unreadable completion",
    };
    VendorError::Network(message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{GeminiStreamCheck, LineBuffer};

    #[test]
    fn gemini_checker_preserves_array_wrapped_tool_arguments_through_eof() {
        let raw = concat!(
            r#"[{"candidates":[{"content":{"parts":[{"functionCall":{"name":"ping","args":{"items":["#,
            "\n",
            r#"  {"error":{"message":"ordinary tool data"}}"#,
            "\n",
            r#"]}}}]},"finishReason":"STOP"}]}]"#,
        );
        let mut check = GeminiStreamCheck::default();
        let mut lines = LineBuffer::default();
        let mut body = Vec::new();
        let mut offset = 0;
        for chunk in raw.as_bytes().chunks(7) {
            lines
                .push(chunk, Some(&mut body), |line| {
                    let result = check.line(line, offset);
                    offset += line.len() + 1;
                    result
                })
                .unwrap();
        }
        check
            .line(&lines.take_pending(Some(&mut body)), offset)
            .unwrap();
        check.finish(&body).unwrap();
        assert_eq!(body, raw.as_bytes());
    }
}
