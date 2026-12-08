use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nacho_contracts::llm::ImageAttachment;
use runtime_process::ProcessGuard;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::host::{HostError, HostFuture};

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, HostError>>>>>;
type WriterHandle = Arc<tokio::sync::Mutex<Box<dyn AsyncWrite + Unpin + Send>>>;
type UpdateSink = Arc<Mutex<Option<ActivePrompt>>>;

struct ActivePrompt {
    request_id: u64,
    session_id: String,
    updates: mpsc::UnboundedSender<Value>,
}
type AllowedServers = Arc<Mutex<Vec<String>>>;

pub struct PromptInput<'a> {
    pub text: &'a str,
    pub images: &'a [ImageAttachment],
}

pub struct AcpClient {
    next_id: AtomicU64,
    negotiated_protocol_version: AtomicU64,
    writer: WriterHandle,
    pending: PendingMap,
    updates_tx: UpdateSink,
    allowed_mcp_servers: AllowedServers,
    process: Arc<tokio::sync::Mutex<Option<Arc<dyn ProcessGuard>>>>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for AcpClient {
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

impl AcpClient {
    pub fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_stream(reader, writer, None, vec!["sandbox".to_owned()])
    }

    pub(crate) fn from_stream<R, W>(
        reader: R,
        writer: W,
        process: Option<Arc<dyn ProcessGuard>>,
        allowed_mcp_servers: Vec<String>,
    ) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer: WriterHandle = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let updates_tx: UpdateSink = Arc::new(Mutex::new(None));
        let allowed_mcp_servers: AllowedServers = Arc::new(Mutex::new(allowed_mcp_servers));
        let reader_task = spawn_reader(
            reader,
            ReaderHandles {
                writer: Arc::clone(&writer),
                pending: Arc::clone(&pending),
                updates_tx: Arc::clone(&updates_tx),
                allowed_mcp_servers: Arc::clone(&allowed_mcp_servers),
                process: process.clone(),
            },
        );
        Self {
            next_id: AtomicU64::new(1),
            negotiated_protocol_version: AtomicU64::new(1),
            writer,
            pending,
            updates_tx,
            allowed_mcp_servers,
            process: Arc::new(tokio::sync::Mutex::new(process)),
            reader_task: Mutex::new(Some(reader_task)),
        }
    }

    pub fn negotiated_protocol_version(&self) -> u64 {
        self.negotiated_protocol_version.load(Ordering::SeqCst)
    }

    fn set_allowed_mcp_servers(&self, mcp_servers: &[Value]) {
        let names = crate::mcp::allowed_mcp_server_names(mcp_servers);
        *self
            .allowed_mcp_servers
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = names;
    }

    pub async fn initialize(&self) -> Result<Value, HostError> {
        let res = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": { "name": "dyna-agent-cli", "version": "0.1.0" },
                }),
            )
            .await?;
        let negotiated = res
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        self.negotiated_protocol_version
            .store(negotiated, Ordering::SeqCst);
        Ok(res)
    }

    pub async fn authenticate(&self, method_id: &str) -> Result<Value, HostError> {
        self.request("authenticate", json!({ "methodId": method_id }))
            .await
    }

    pub async fn session_new(
        &self,
        cwd: &Path,
        mcp_servers: Vec<Value>,
        meta: Option<Value>,
    ) -> Result<String, HostError> {
        self.set_allowed_mcp_servers(&mcp_servers);
        let mut params = json!({
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        let res = self.request("session/new", params).await?;
        res.get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| HostError::new("acp_protocol", "session/new missing sessionId"))
    }

    pub async fn session_resume(
        &self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: Vec<Value>,
        meta: Option<Value>,
    ) -> Result<Value, HostError> {
        self.set_allowed_mcp_servers(&mcp_servers);
        let mut params = json!({
            "sessionId": session_id,
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        self.request("session/resume", params).await
    }

    pub async fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: Value,
    ) -> Result<Value, HostError> {
        self.request(
            "session/set_config_option",
            json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            }),
        )
        .await
    }

    pub(crate) async fn submit_prompt(
        &self,
        session_id: &str,
        input: PromptInput<'_>,
        updates: mpsc::UnboundedSender<Value>,
    ) -> Result<HostFuture<'_, Result<Value, HostError>>, HostError> {
        let params = json!({
            "sessionId": session_id,
            "prompt": prompt_blocks(input.text, input.images),
        });
        let response = self
            .send_request("session/prompt", params, Some((session_id, updates)))
            .await?;
        Ok(Box::pin(read_response("session/prompt", response)))
    }

    pub async fn session_steer(
        &self,
        session_id: &str,
        prompt: &str,
        images: &[ImageAttachment],
    ) -> Result<Value, HostError> {
        self.request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt_blocks(prompt, images),
            }),
        )
        .await
    }

    pub async fn session_cancel(&self, session_id: &str) -> Result<(), HostError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id },
        });
        write_message(&self.writer, &msg).await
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
        self.updates_tx
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        fail_pending(&self.pending);
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, HostError> {
        read_response(method, self.send_request(method, params, None).await?).await
    }

    async fn send_request(
        &self,
        method: &str,
        params: Value,
        prompt: Option<(&str, mpsc::UnboundedSender<Value>)>,
    ) -> Result<oneshot::Receiver<Result<Value, HostError>>, HostError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Some((session_id, updates)) = prompt {
            let mut active = self
                .updates_tx
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if active.is_some() {
                return Err(HostError::new(
                    "prompt_dropped",
                    "A previous ACP prompt is still active; no new prompt was sent.",
                ));
            }
            *active = Some(ActivePrompt {
                request_id: id,
                session_id: session_id.to_owned(),
                updates,
            });
        }
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = write_message(&self.writer, &msg).await {
            finish_prompt(&self.updates_tx, id);
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(err);
        }
        Ok(rx)
    }
}

async fn read_response(
    method: &str,
    response: oneshot::Receiver<Result<Value, HostError>>,
) -> Result<Value, HostError> {
    response
        .await
        .map_err(|_| HostError::new("acp_closed", format!("ACP closed during {method}")))?
}

fn prompt_blocks(prompt: &str, images: &[ImageAttachment]) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(1 + images.len());
    blocks.push(json!({ "type": "text", "text": prompt }));
    for img in images {
        blocks.push(json!({
            "type": "image",
            "data": img.data_base64,
            "mimeType": img.mime_type,
        }));
    }
    blocks
}

async fn write_message(writer: &WriterHandle, value: &Value) -> Result<(), HostError> {
    let mut bytes =
        serde_json::to_vec(value).map_err(|err| HostError::new("acp_encode", err.to_string()))?;
    bytes.push(b'\n');
    let mut guard = writer.lock().await;
    guard
        .write_all(&bytes)
        .await
        .map_err(|err| HostError::new("acp_write", err.to_string()))?;
    guard
        .flush()
        .await
        .map_err(|err| HostError::new("acp_write", err.to_string()))
}

struct ReaderHandles {
    writer: WriterHandle,
    pending: PendingMap,
    updates_tx: UpdateSink,
    allowed_mcp_servers: AllowedServers,
    process: Option<Arc<dyn ProcessGuard>>,
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    handles: ReaderHandles,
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
            handle_incoming(
                &handles.writer,
                &handles.pending,
                &handles.updates_tx,
                &handles.allowed_mcp_servers,
                msg,
            )
            .await;
        }
        if let Some(process) = handles.process {
            let _ = process.kill().await;
        }
        handles
            .updates_tx
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        fail_pending(&handles.pending);
    })
}

async fn handle_incoming(
    writer: &WriterHandle,
    pending: &PendingMap,
    updates_tx: &UpdateSink,
    allowed_mcp_servers: &AllowedServers,
    msg: Value,
) {
    let has_id = msg.get("id").is_some_and(|id| !id.is_null());
    let method = msg.get("method").and_then(Value::as_str);
    match (has_id, method) {
        (true, Some("session/request_permission")) => {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let allowed = allowed_mcp_servers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let reply = json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": permission_decision(&params, &allowed),
            });
            let _ = write_message(writer, &reply).await;
        }
        (true, Some(other)) => {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "error": { "code": -32601, "message": format!("unsupported client method {other}") },
            });
            let _ = write_message(writer, &reply).await;
        }
        (true, None) => deliver_response(pending, updates_tx, msg),
        (false, Some("session/update")) => {
            if let Some(params) = msg.get("params")
                && let Some(active) = updates_tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                && params["sessionId"].as_str() == Some(active.session_id.as_str())
            {
                let _ = active.updates.send(params.clone());
            }
        }
        _ => {}
    }
}

fn finish_prompt(updates_tx: &UpdateSink, request_id: u64) {
    let mut active = updates_tx.lock().unwrap_or_else(|err| err.into_inner());
    if active
        .as_ref()
        .is_some_and(|prompt| prompt.request_id == request_id)
    {
        *active = None;
    }
}

fn deliver_response(pending: &PendingMap, updates_tx: &UpdateSink, msg: Value) {
    let Some(id) = msg.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some(tx) = pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) else {
        return;
    };
    finish_prompt(updates_tx, id);
    let result = if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("ACP error")
            .to_owned();
        Err(HostError::vendor_reply(format!("acp_{code}"), message))
    } else {
        msg.get("result")
            .cloned()
            .ok_or_else(|| HostError::new("acp_protocol", "ACP response omitted result and error"))
    };
    let _ = tx.send(result);
}

fn fail_pending(pending: &PendingMap) {
    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(HostError::new("acp_closed", "ACP stream closed")));
    }
}

pub(crate) fn permission_decision(params: &Value, allowed_servers: &[String]) -> Value {
    let allowed = is_allowed_mcp_call(params, allowed_servers);
    let wanted_kind = if allowed { "allow_once" } else { "reject_once" };
    let option_id = params
        .get("options")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter().find_map(|opt| {
                (opt.get("kind").and_then(Value::as_str) == Some(wanted_kind))
                    .then(|| opt.get("optionId").and_then(Value::as_str))
                    .flatten()
            })
        })
        .unwrap_or(wanted_kind);
    json!({
        "outcome": {
            "outcome": "selected",
            "optionId": option_id,
        }
    })
}

fn is_allowed_mcp_call(params: &Value, allowed_servers: &[String]) -> bool {
    let tool = params.get("toolCall").unwrap_or(params);
    let Some(name) = tool.get("name").and_then(Value::as_str) else {
        return false;
    };
    if is_mcp_tool_name(name, allowed_servers) {
        return true;
    }
    if name != "call_mcp_tool" {
        return false;
    }
    let raw = tool.get("rawInput").unwrap_or(&Value::Null);
    let server = raw
        .get("ServerName")
        .or_else(|| raw.get("serverName"))
        .or_else(|| raw.get("server"))
        .and_then(Value::as_str);
    server.is_some_and(|s| allowed_servers.iter().any(|allowed| allowed == s))
}

fn is_mcp_tool_name(name: &str, allowed_servers: &[String]) -> bool {
    allowed_servers.iter().any(|server| {
        !server.is_empty()
            && (name
                .strip_prefix("mcp_")
                .and_then(|rest| rest.strip_prefix(server.as_str()))
                .is_some_and(|rest| rest.starts_with('_'))
                || name
                    .strip_prefix(server.as_str())
                    .is_some_and(|rest| rest.starts_with('/')))
    })
}
