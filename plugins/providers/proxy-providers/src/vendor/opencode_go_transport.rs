use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use futures_util::StreamExt;
use llm::fault::Fault;
use llm::transport::Transport;
use nacho_contracts::http::{
    HttpRequest as CodecRequest, HttpResponse as CodecResponse, HttpStreamReq, SseDeltaExtractor,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_kernel::{Context, Payload};
use serde_json::Value;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::context_cell::ContextCell;
use crate::http_client::{
    BodyStream, DEFAULT_MAX_BODY_BYTES, HttpClientError, HttpMethod, HttpRequest, HttpResponse,
    HttpTransport, OrderedHeaders, RedirectMode,
};
use crate::line_buffer::LineBuffer;
use crate::stream_draft::StreamDraft;
use crate::vendor::VendorError;

const CANCEL_NS: &str = "loop_cancel";
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(200);

/// One bridge per codec invocation. An observed Stop bypasses the codec's final
/// parser and preserves only the text already extracted from complete lines.
pub(super) struct CodecTransport<'a> {
    http: &'a dyn HttpTransport,
    ctx: &'a ContextCell,
    cancelled: Mutex<Option<String>>,
}

impl<'a> CodecTransport<'a> {
    pub(super) fn new(http: &'a dyn HttpTransport, ctx: &'a ContextCell) -> Self {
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
}

impl Transport for CodecTransport<'_> {
    async fn request(&self, request: &CodecRequest) -> Result<CodecResponse, Fault> {
        let resp = self
            .http
            .send(post(
                &request.url,
                &request.headers,
                request.body.as_deref(),
            ))
            .await
            .map_err(transport_fault)?;
        codec_response(resp)
    }

    async fn request_stream(&self, request: &HttpStreamReq) -> Result<CodecResponse, Fault> {
        let resp = self
            .http
            .send_stream(post(
                &request.url,
                &request.headers,
                request.body.as_deref(),
            ))
            .await
            .map_err(transport_fault)?;
        let session_id = request.session_id.trim();
        let session = (!session_id.is_empty()).then_some(session_id);
        let mut draft = StreamDraft::new(self.ctx, session);
        let ctx = self.ctx.get();
        let mut stream = resp.body;
        let extractor = request
            .delta_extractor
            .as_ref()
            .filter(|_| (200..300).contains(&resp.status));
        let body = read_body(
            &mut stream,
            extractor,
            ctx.as_ref().zip(session),
            &mut draft,
        )
        .await;
        drop(stream);
        draft.finish().await;
        let Some(body) = body? else {
            *self.cancelled.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(draft.text().to_owned());
            return Err(Fault::new("pool_stopped", "OpenCode Go completion stopped"));
        };
        codec_response(HttpResponse {
            status: resp.status,
            headers: resp.headers,
            body,
        })
    }

    async fn call(&self, _service: &str, _method: &str, _input: &Value) -> Result<Value, Fault> {
        Err(Fault::new(
            "unsupported",
            "OpenCode Go codec service calls are unsupported",
        ))
    }
}

async fn read_body(
    stream: &mut BodyStream<HttpClientError>,
    extractor: Option<&SseDeltaExtractor>,
    stop: Option<(&Context, &str)>,
    draft: &mut StreamDraft,
) -> Result<Option<Vec<u8>>, Fault> {
    let mut body = Vec::new();
    let mut lines = LineBuffer::default();
    let mut timer = interval_at(
        Instant::now() + CANCEL_CHECK_INTERVAL,
        CANCEL_CHECK_INTERVAL,
    );
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let chunk = tokio::select! {
            biased;
            _ = timer.tick(), if stop.is_some() => {
                if let Some((ctx, session_id)) = stop
                    && stop_requested(ctx, session_id).await
                {
                    return Ok(None);
                }
                // Flush throttled text even if the upstream body is idle.
                draft.tick().await;
                continue;
            }
            chunk = stream.next() => chunk.transpose().map_err(transport_fault)?,
        };
        let Some(chunk) = chunk else { break };
        // PoolHttpClient bounds the upstream bytes before yielding each chunk.
        body.extend_from_slice(&chunk);
        if let Some(extractor) = extractor {
            lines.push(&chunk, |line| extract_text(extractor, line, draft))?;
            draft.tick().await;
        }
    }
    if let Some(extractor) = extractor {
        extract_text(extractor, &lines.take_pending(), draft)?;
    }
    Ok(Some(body))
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

async fn stop_requested(ctx: &Context, session_id: &str) -> bool {
    let req = KvGetReq {
        namespace: CANCEL_NS.to_owned(),
        key: session_id.to_owned(),
    };
    let Ok(payload) = Payload::json(&req) else {
        return false;
    };
    let Ok(out) = ctx.call_service(services::STORAGE, "kv_get", payload).await else {
        return false;
    };
    out.parse_json::<KvGetRes>()
        .is_ok_and(|res| res.value.is_some())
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
    // Only the status is used on failures. Do not hand upstream error text to
    // the codec, and don't turn a binary error page into a transport failure.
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
    if let Some(status) = code.strip_prefix("http_").and_then(|raw| raw.parse().ok()) {
        return VendorError::HttpStatus {
            status,
            code: format!("http_{status}"),
            message: format!("OpenCode Go returned HTTP {status}"),
            retry_after_secs: None,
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
