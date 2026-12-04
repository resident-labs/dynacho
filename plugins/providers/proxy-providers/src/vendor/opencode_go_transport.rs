use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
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
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};

use crate::context_cell::ContextCell;
use crate::http_client::{
    DEFAULT_MAX_BODY_BYTES, HttpClientError, HttpMethod, HttpRequest, HttpResponse, HttpTransport,
    OrderedHeaders, RedirectMode,
};
use crate::line_buffer::LineBuffer;
use crate::stream_draft::StreamDraft;
use crate::vendor::VendorError;

const CANCEL_NS: &str = "loop_cancel";
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(200);

/// One bridge per codec invocation. An observed Stop bypasses the codec's final
/// parser and preserves only the text already extracted from complete lines.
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
        let mut resp = resp.map_err(transport_fault)?;
        let extractor = request
            .delta_extractor
            .as_ref()
            .filter(|_| (200..300).contains(&resp.status));
        let mut body = Vec::new();
        let mut lines = LineBuffer::default();
        loop {
            let Some(next) = stop.wait(resp.body.next(), draft).await else {
                return Ok(None);
            };
            let Some(chunk) = next.transpose().map_err(transport_fault)? else {
                break;
            };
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
        codec_response(HttpResponse {
            status: resp.status,
            headers: resp.headers,
            body,
        })
        .map(Some)
    }
}

impl Transport for CodecTransport {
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
        let session_id = request.session_id.trim();
        let session = (!session_id.is_empty()).then_some(session_id);
        let mut draft = StreamDraft::new(&self.ctx, session);
        // read_stream drops the opening request or body before the final flush.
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

struct StopWatch<'a> {
    target: Option<(Context, &'a str)>,
    timer: Interval,
}

impl<'a> StopWatch<'a> {
    fn new(target: Option<(Context, &'a str)>) -> Self {
        let mut timer = interval_at(
            Instant::now() + CANCEL_CHECK_INTERVAL,
            CANCEL_CHECK_INTERVAL,
        );
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self { target, timer }
    }

    /// Use one clock across the header wait and every body read. Only the I/O
    /// future is dropped on Stop, never a draft flush already in progress.
    async fn wait<F: Future>(&mut self, io: F, draft: &mut StreamDraft) -> Option<F::Output> {
        tokio::pin!(io);
        loop {
            tokio::select! {
                biased;
                _ = self.timer.tick(), if self.target.is_some() => {
                    if let Some((ctx, session_id)) = &self.target
                        && stop_requested(ctx, session_id).await
                    {
                        return None;
                    }
                    // Flush throttled text even if the upstream body is idle.
                    draft.tick().await;
                }
                ready = &mut io => return Some(ready),
            }
        }
    }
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
