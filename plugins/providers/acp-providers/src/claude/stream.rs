use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nacho_contracts::llm::ImageAttachment;
use runtime_process::ProcessGuard;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::acp::PromptInput;
use crate::host::{HostError, HostFuture};

type WriterHandle = Arc<tokio::sync::Mutex<Box<dyn AsyncWrite + Unpin + Send>>>;
type PendingControls = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, HostError>>>>>;
type ActiveTurnSlot = Arc<Mutex<Option<ActiveTurn>>>;

struct ActiveTurn {
    session_id: String,
    updates_tx: mpsc::UnboundedSender<Value>,
    done_tx: oneshot::Sender<Result<Value, HostError>>,
    current_msg_id: Option<String>,
    streamed_text_ids: HashSet<String>,
    streamed_thinking_ids: HashSet<String>,
    last_rate_limit_reset: Option<i64>,
}

pub struct ClaudeStreamClient {
    next_id: AtomicU64,
    session_id: String,
    writer: WriterHandle,
    pending_controls: PendingControls,
    active_turn: ActiveTurnSlot,
    process: Arc<tokio::sync::Mutex<Option<Arc<dyn ProcessGuard>>>>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ClaudeStreamClient {
    fn drop(&mut self) {
        if let Some(task) = self
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

impl ClaudeStreamClient {
    pub fn from_io<R, W>(reader: R, writer: W, session_id: String) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_stream(
            reader,
            writer,
            session_id,
            None,
            (vec!["sandbox".to_owned()], None),
        )
    }

    pub(crate) fn from_stream<R, W>(
        reader: R,
        writer: W,
        session_id: String,
        process: Option<Arc<dyn ProcessGuard>>,
        (allowed_mcp_servers, direct_tool): (Vec<String>, Option<String>),
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer: WriterHandle = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let pending_controls: PendingControls = Arc::new(Mutex::new(HashMap::new()));
        let active_turn: ActiveTurnSlot = Arc::new(Mutex::new(None));
        let reader_task = spawn_reader(
            reader,
            ClaudeReaderHandles {
                writer: Arc::clone(&writer),
                pending_controls: Arc::clone(&pending_controls),
                active_turn: Arc::clone(&active_turn),
                allowed_mcp_servers: Arc::new(allowed_mcp_servers),
                direct_tool,
                process: process.clone(),
            },
        );
        Self {
            next_id: AtomicU64::new(1),
            session_id,
            writer,
            pending_controls,
            active_turn,
            process: Arc::new(tokio::sync::Mutex::new(process)),
            reader_task: Mutex::new(Some(reader_task)),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub async fn initialize(&self) -> Result<Value, HostError> {
        self.control_request(json!({ "subtype": "initialize" })).await
    }

    pub async fn set_model(&self, model: &str) -> Result<Value, HostError> {
        self.control_request(json!({
            "subtype": "set_model",
            "model": model,
        }))
        .await
    }

    pub(crate) async fn submit_prompt(
        &self,
        input: PromptInput<'_>,
        updates: mpsc::UnboundedSender<Value>,
    ) -> Result<HostFuture<'_, Result<Value, HostError>>, HostError> {
        let (done_tx, done_rx) = oneshot::channel();
        {
            let mut guard = self.active_turn.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_some() {
                return Err(HostError::new(
                    "prompt_dropped",
                    "A previous Claude prompt is still active; no new prompt was sent.",
                ));
            }
            *guard = Some(ActiveTurn {
                session_id: self.session_id.clone(),
                updates_tx: updates,
                done_tx,
                current_msg_id: None,
                streamed_text_ids: HashSet::new(),
                streamed_thinking_ids: HashSet::new(),
                last_rate_limit_reset: None,
            });
        }
        let msg = user_message(input.text, input.images);
        if let Err(err) = write_frame(&self.writer, &msg).await {
            let _ = self
                .active_turn
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            return Err(err);
        }
        Ok(Box::pin(async move {
            done_rx
                .await
                .map_err(|_| HostError::new("claude_closed", "Claude stream closed during prompt"))?
        }))
    }

    pub async fn steer(&self, prompt: &str, images: &[ImageAttachment]) -> Result<Value, HostError> {
        let msg = user_message(prompt, images);
        write_frame(&self.writer, &msg).await?;
        Ok(json!({ "queued": true }))
    }

    pub async fn cancel(&self) -> Result<(), HostError> {
        let id = format!("req_{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let msg = json!({
            "type": "control_request",
            "request_id": id,
            "request": { "subtype": "interrupt" },
        });
        write_frame(&self.writer, &msg).await
    }

    pub async fn kill(&self) -> std::io::Result<()> {
        if let Some(process) = self.process.lock().await.take() {
            process.kill().await?;
        }
        if let Some(task) = self
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
        fail_all(&self.pending_controls, &self.active_turn);
        Ok(())
    }

    async fn control_request(&self, request: Value) -> Result<Value, HostError> {
        let id = format!("req_{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending_controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), tx);
        let msg = json!({
            "type": "control_request",
            "request_id": id,
            "request": request,
        });
        if let Err(err) = write_frame(&self.writer, &msg).await {
            self.pending_controls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(err);
        }
        rx.await.map_err(|_| {
            HostError::new("claude_closed", "Claude stream closed during control request")
        })?
    }
}

fn user_message(text: &str, images: &[ImageAttachment]) -> Value {
    let content = if images.is_empty() {
        Value::String(text.to_owned())
    } else {
        let mut blocks = Vec::with_capacity(1 + images.len());
        blocks.push(json!({ "type": "text", "text": text }));
        for img in images {
            blocks.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": img.mime_type,
                    "data": img.data_base64,
                }
            }));
        }
        Value::Array(blocks)
    };
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content,
        },
        "parent_tool_use_id": Value::Null,
    })
}

async fn write_frame(writer: &WriterHandle, value: &Value) -> Result<(), HostError> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|err| HostError::new("claude_encode", err.to_string()))?;
    bytes.push(b'\n');
    let mut guard = writer.lock().await;
    guard
        .write_all(&bytes)
        .await
        .map_err(|err| HostError::new("claude_write", err.to_string()))?;
    guard
        .flush()
        .await
        .map_err(|err| HostError::new("claude_write", err.to_string()))
}

struct ClaudeReaderHandles {
    writer: WriterHandle,
    pending_controls: PendingControls,
    active_turn: ActiveTurnSlot,
    allowed_mcp_servers: Arc<Vec<String>>,
    direct_tool: Option<String>,
    process: Option<Arc<dyn ProcessGuard>>,
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    handles: ClaudeReaderHandles,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            handle_frame(&handles, msg).await;
        }
        if let Some(process) = handles.process {
            let _ = process.kill().await;
        }
        fail_all(&handles.pending_controls, &handles.active_turn);
    })
}

async fn handle_frame(handles: &ClaudeReaderHandles, msg: Value) {
    let kind = msg.get("type").and_then(Value::as_str).unwrap_or_default();
    if matches!(
        kind,
        "stream_event" | "assistant" | "user" | "rate_limit_event" | "result"
    ) && let Some(session_id) = msg["session_id"].as_str()
        && handles
            .active_turn
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .is_some_and(|turn| turn.session_id != session_id)
    {
        return;
    }
    match kind {
        "system" => handle_system_frame(handles.direct_tool.as_deref(), &msg),
        "control_response" => handle_control_response(&handles.pending_controls, &msg),
        "control_request" => {
            handle_inbound_control(
                &handles.writer,
                &handles.allowed_mcp_servers,
                handles.direct_tool.as_deref(),
                &msg,
            )
            .await
        }
        "stream_event" => handle_stream_event(&handles.active_turn, &msg),
        "assistant" => handle_assistant_message(&handles.active_turn, &msg),
        "user" => handle_user_message(&handles.active_turn, &msg),
        "rate_limit_event" => handle_rate_limit_event(&handles.active_turn, &msg),
        "result" => handle_result(&handles.active_turn, msg),
        _ => {}
    }
}

pub(crate) fn parse_init_tools(msg: &Value) -> Option<Vec<&str>> {
    msg.get("tools")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect()
}

fn handle_system_frame(direct_tool: Option<&str>, msg: &Value) {
    if direct_tool.is_none()
        || msg.get("subtype").and_then(Value::as_str) != Some("init")
        || !tracing::enabled!(target: "dyna_acp_cli", tracing::Level::DEBUG)
    {
        return;
    }
    let session_id = msg
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let version = msg
        .get("claude_code_version")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if let Some(tools) = parse_init_tools(msg) {
        tracing::debug!(
            target: "dyna_acp_cli",
            claude_session_id = %session_id,
            claude_code_version = %version,
            tools_count = tools.len(),
            tools = ?tools,
            "claude stream init advertisement"
        );
    } else {
        tracing::debug!(
            target: "dyna_acp_cli",
            claude_session_id = %session_id,
            claude_code_version = %version,
            tools_malformed = true,
            "claude stream init advertisement"
        );
    }
}

fn handle_control_response(pending_controls: &PendingControls, msg: &Value) {
    let Some(resp) = msg.get("response") else {
        return;
    };
    let Some(req_id) = resp.get("request_id").and_then(Value::as_str) else {
        return;
    };
    let Some(tx) = pending_controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(req_id)
    else {
        return;
    };
    let subtype = resp.get("subtype").and_then(Value::as_str).unwrap_or_default();
    let result = if subtype == "success" {
        Ok(resp.get("response").cloned().unwrap_or(Value::Null))
    } else {
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Claude control request failed");
        Err(HostError::vendor_reply("claude_control", err))
    };
    let _ = tx.send(result);
}

async fn handle_inbound_control(
    writer: &WriterHandle,
    allowed_mcp_servers: &[String],
    direct_tool: Option<&str>,
    msg: &Value,
) {
    let Some(req_id) = msg.get("request_id").and_then(Value::as_str) else {
        return;
    };
    let request = msg.get("request").unwrap_or(&Value::Null);
    let subtype = request
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reply = if subtype == "can_use_tool" {
        json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": req_id,
                "response": can_use_tool_decision(request, allowed_mcp_servers, direct_tool),
            }
        })
    } else {
        json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": req_id,
                "error": format!("unsupported control request {subtype}"),
            }
        })
    };
    let _ = write_frame(writer, &reply).await;
}

pub(crate) fn can_use_tool_decision(
    request: &Value,
    allowed_servers: &[String],
    direct_tool: Option<&str>,
) -> Value {
    let tool_name = request
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let allowed = match direct_tool {
        Some(tool) => is_allowed_claude_narrow_tool(tool_name, allowed_servers, tool),
        None => is_allowed_claude_mcp_tool(tool_name, allowed_servers),
    };
    if allowed {
        let input = request.get("input").cloned().unwrap_or_else(|| json!({}));
        json!({
            "behavior": "allow",
            "updatedInput": input,
        })
    } else {
        json!({
            "behavior": "deny",
            "message": "Built-in tools are disabled. Use only the sandbox and configured MCP tools.",
        })
    }
}

fn is_allowed_claude_narrow_tool(
    name: &str,
    allowed_servers: &[String],
    direct_tool: &str,
) -> bool {
    !direct_tool.is_empty()
        && allowed_servers.iter().any(|server| server == "sandbox")
        && name.strip_prefix("mcp__sandbox__") == Some(direct_tool)
}

pub(crate) fn is_allowed_claude_mcp_tool(name: &str, allowed_servers: &[String]) -> bool {
    allowed_servers.iter().any(|server| {
        !server.is_empty()
            && name
                .strip_prefix("mcp__")
                .and_then(|rest| rest.strip_prefix(server.as_str()))
                .is_some_and(|rest| rest.starts_with("__"))
    })
}

fn handle_stream_event(active_turn: &ActiveTurnSlot, msg: &Value) {
    let Some(event) = msg.get("event") else {
        return;
    };
    let mut guard = active_turn.lock().unwrap_or_else(|e| e.into_inner());
    let Some(turn) = guard.as_mut() else {
        return;
    };
    match event.get("type").and_then(Value::as_str).unwrap_or_default() {
        "message_start" => {
            turn.current_msg_id = event
                .get("message")
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "content_block_delta" => {
            let Some(delta) = event.get("delta") else {
                return;
            };
            match delta.get("type").and_then(Value::as_str).unwrap_or_default() {
                "text_delta" => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        if let Some(id) = &turn.current_msg_id {
                            turn.streamed_text_ids.insert(id.clone());
                        }
                        let _ = turn.updates_tx.send(json!({
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "text": text },
                            }
                        }));
                    }
                }
                "thinking_delta" => {
                    if let Some(thinking) = delta.get("thinking").and_then(Value::as_str)
                        && !thinking.is_empty()
                    {
                        if let Some(id) = &turn.current_msg_id {
                            turn.streamed_thinking_ids.insert(id.clone());
                        }
                        let _ = turn.updates_tx.send(json!({
                            "update": {
                                "sessionUpdate": "agent_thought_chunk",
                                "content": { "text": thinking },
                            }
                        }));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn handle_assistant_message(active_turn: &ActiveTurnSlot, msg: &Value) {
    let Some(message) = msg.get("message") else {
        return;
    };
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return;
    };
    let msg_id = message.get("id").and_then(Value::as_str);
    let mut guard = active_turn.lock().unwrap_or_else(|e| e.into_inner());
    let Some(turn) = guard.as_mut() else {
        return;
    };
    let text_streamed = msg_id.is_some_and(|id| turn.streamed_text_ids.contains(id));
    let thinking_streamed = msg_id.is_some_and(|id| turn.streamed_thinking_ids.contains(id));
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or_default() {
            "tool_use" => {
                let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = block.get("name").and_then(Value::as_str).unwrap_or_default();
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                let _ = turn.updates_tx.send(json!({
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "title": name,
                        "rawInput": input,
                    }
                }));
            }
            "text" if !text_streamed => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    let _ = turn.updates_tx.send(json!({
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "text": text },
                        }
                    }));
                }
            }
            "thinking" if !thinking_streamed => {
                if let Some(thinking) = block.get("thinking").and_then(Value::as_str)
                    && !thinking.is_empty()
                {
                    let _ = turn.updates_tx.send(json!({
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": { "text": thinking },
                        }
                    }));
                }
            }
            _ => {}
        }
    }
}

fn handle_user_message(active_turn: &ActiveTurnSlot, msg: &Value) {
    let Some(blocks) = msg
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let guard = active_turn.lock().unwrap_or_else(|e| e.into_inner());
    let Some(turn) = guard.as_ref() else {
        return;
    };
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let output = block.get("content").cloned().unwrap_or(Value::Null);
        let _ = turn.updates_tx.send(json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": if is_error { "failed" } else { "completed" },
                "rawOutput": output,
            }
        }));
    }
}

fn handle_rate_limit_event(active_turn: &ActiveTurnSlot, msg: &Value) {
    let Some(info) = msg.get("rate_limit_info") else {
        return;
    };
    if info.get("status").and_then(Value::as_str) != Some("rejected") {
        return;
    }
    let reset = info
        .get("resetsAt")
        .or_else(|| info.get("resets_at"))
        .and_then(Value::as_i64)
        .map(|ts| if ts > 1_000_000_000_000 { ts / 1000 } else { ts });
    if let Some(ts) = reset
        && let Some(turn) = active_turn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
    {
        turn.last_rate_limit_reset = Some(ts);
    }
}

fn handle_result(active_turn: &ActiveTurnSlot, msg: Value) {
    let Some(turn) = active_turn
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return;
    };
    if let Some(usage) = msg.get("usage") {
        let input = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_creation = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached_read = usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let _ = turn.updates_tx.send(json!({
            "update": {
                "sessionUpdate": "usage_update",
                "inputTokens": input.saturating_add(cache_creation),
                "cachedReadTokens": cached_read,
                "outputTokens": output,
            }
        }));
    }
    let is_error = msg
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let subtype = msg
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("success");
    if is_error || subtype != "success" {
        let err_msg = format_result_error(&msg, turn.last_rate_limit_reset);
        let _ = turn
            .done_tx
            .send(Err(HostError::vendor_reply("claude_result_error", err_msg)));
    } else {
        let _ = turn.done_tx.send(Ok(msg));
    }
}

fn format_result_error(msg: &Value, rate_limit_reset: Option<i64>) -> String {
    let mut parts = Vec::new();
    if let Some(status) = msg.get("api_error_status").and_then(Value::as_u64) {
        parts.push(format!("status:{status}"));
    }
    if let Some(subtype) = msg.get("subtype").and_then(Value::as_str)
        && subtype != "success"
    {
        parts.push(subtype.to_owned());
    }
    if let Some(text) = msg.get("result").and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        parts.push(text.trim().to_owned());
    } else if let Some(errors) = msg.get("errors").and_then(Value::as_array) {
        let joined: Vec<&str> = errors.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            parts.push(joined.join("; "));
        }
    }
    if let Some(ts) = rate_limit_reset {
        parts.push(format!("resets_at:{ts}"));
    }
    if parts.is_empty() {
        "Claude turn failed".to_owned()
    } else {
        parts.join(" ")
    }
}

fn fail_all(pending_controls: &PendingControls, active_turn: &ActiveTurnSlot) {
    for (_, tx) in pending_controls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
    {
        let _ = tx.send(Err(HostError::new("claude_closed", "Claude stream closed")));
    }
    if let Some(turn) = active_turn
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = turn
            .done_tx
            .send(Err(HostError::new("claude_closed", "Claude stream closed")));
    }
}
