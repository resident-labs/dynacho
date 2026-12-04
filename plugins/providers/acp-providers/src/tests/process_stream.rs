use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runtime_process::{
    AGENT_CLI_RUNTIME_SERVICE, METHOD_PROCESS_CLOSE, METHOD_PROCESS_READ, METHOD_PROCESS_SPAWN,
    METHOD_PROCESS_WRITE, ProcessCloseReq, ProcessReadReq, ProcessReadRes, ProcessSpawnReq,
    ProcessSpawnRes, ProcessWriteReq,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Mutex as AsyncMutex;

use crate::acp::PromptInput;
use crate::client::SessionClient;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::vendor::{VendorLaunchSpec, VendorTransport};

struct MockProcess {
    to_peer: AsyncMutex<Option<DuplexStream>>,
    from_peer: AsyncMutex<DuplexStream>,
}

struct MockRuntimeHost {
    processes: Mutex<HashMap<String, Arc<MockProcess>>>,
    events: Mutex<Vec<String>>,
    transport: VendorTransport,
    fail_reads: AtomicBool,
    exit_after_first_prompt: AtomicBool,
}

impl MockRuntimeHost {
    fn new(transport: VendorTransport) -> Self {
        Self {
            processes: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            transport,
            fail_reads: AtomicBool::new(false),
            exit_after_first_prompt: AtomicBool::new(false),
        }
    }

    fn spawn_peer(&self, _req: ProcessSpawnReq) -> Result<Value, HostError> {
        let (to_peer, peer_in) = tokio::io::duplex(64 * 1024);
        let (peer_out, from_peer) = tokio::io::duplex(64 * 1024);
        let transport = self.transport;
        let exit_after_one = self.exit_after_first_prompt.load(Ordering::SeqCst);
        tokio::spawn(async move {
            run_mock_peer(transport, peer_in, peer_out, exit_after_one).await;
        });
        let pid = "0123456789abcdef0123456789abcdef".to_owned();
        let proc = Arc::new(MockProcess {
            to_peer: AsyncMutex::new(Some(to_peer)),
            from_peer: AsyncMutex::new(from_peer),
        });
        self.processes.lock().unwrap().insert(pid.clone(), proc);
        encode(&ProcessSpawnRes { process_id: pid })
    }

    fn lookup(&self, pid: &str) -> Result<Arc<MockProcess>, HostError> {
        self.processes
            .lock()
            .unwrap()
            .get(pid)
            .cloned()
            .ok_or_else(|| HostError::new("process_not_found", "unknown process"))
    }
}

impl Host for MockRuntimeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let service = service.to_owned();
        let method = method.to_owned();
        Box::pin(async move {
            if service != AGENT_CLI_RUNTIME_SERVICE {
                return Err(HostError::new("unexpected_service", service));
            }
            match method.as_str() {
                METHOD_PROCESS_SPAWN => self.spawn_peer(decode(input)?),
                METHOD_PROCESS_WRITE => self.handle_write(decode(input)?).await,
                METHOD_PROCESS_READ => self.handle_read(decode(input)?).await,
                METHOD_PROCESS_CLOSE => {
                    let req: ProcessCloseReq = decode(input)?;
                    self.processes.lock().unwrap().remove(&req.process_id);
                    Ok(Value::Null)
                }
                other => Err(HostError::new("unknown_method", other)),
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.events.lock().unwrap().push(topic.to_owned());
        Box::pin(async { Ok(Value::Null) })
    }
}

impl MockRuntimeHost {
    async fn handle_write(&self, req: ProcessWriteReq) -> Result<Value, HostError> {
        let proc = self.lookup(&req.process_id)?;
        let mut guard = proc.to_peer.lock().await;
        if !req.data_base64.is_empty() {
            let bytes = STANDARD.decode(&req.data_base64).unwrap();
            let w = guard
                .as_mut()
                .ok_or_else(|| HostError::new("stdin_closed", "stdin closed"))?;
            w.write_all(&bytes)
                .await
                .map_err(|err| HostError::new("process_write", err.to_string()))?;
        }
        if req.eof {
            *guard = None;
        }
        Ok(Value::Null)
    }

    async fn handle_read(&self, req: ProcessReadReq) -> Result<Value, HostError> {
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(HostError::new("read_failed", "simulated reader failure"));
        }
        let proc = self.lookup(&req.process_id)?;
        let mut guard = proc.from_peer.lock().await;
        let mut buf = vec![0u8; req.max_bytes.min(64 * 1024)];
        let n = guard.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            self.processes.lock().unwrap().remove(&req.process_id);
            return encode(&ProcessReadRes {
                stream: "stdout".to_owned(),
                data_base64: String::new(),
                eof: true,
                exit_code: Some(0),
            });
        }
        encode(&ProcessReadRes {
            stream: "stdout".to_owned(),
            data_base64: STANDARD.encode(&buf[..n]),
            eof: false,
            exit_code: None,
        })
    }
}

async fn run_mock_peer(
    transport: VendorTransport,
    peer_in: DuplexStream,
    mut peer_out: DuplexStream,
    exit_after_one: bool,
) {
    let mut lines = BufReader::new(peer_in).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (reply, is_prompt) = match mock_reply(transport, &msg, &mut peer_out).await {
            Some(pair) => pair,
            None => continue,
        };
        let mut bytes = serde_json::to_vec(&reply).unwrap();
        bytes.push(b'\n');
        if peer_out.write_all(&bytes).await.is_err() {
            break;
        }
        if exit_after_one && is_prompt {
            break;
        }
    }
}

async fn mock_reply(
    transport: VendorTransport,
    msg: &Value,
    peer_out: &mut DuplexStream,
) -> Option<(Value, bool)> {
    match transport {
        VendorTransport::Acp => {
            let id = msg["id"].clone();
            match msg["method"].as_str() {
                Some("initialize") => Some((
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "protocolVersion": 1 } }),
                    false,
                )),
                Some("session/new") => Some((
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "sessionId": "acp_1" } }),
                    false,
                )),
                Some("session/prompt") => {
                    let count = msg["params"]["prompt"][0]["text"]
                        .as_str()
                        .and_then(|t| t.strip_prefix("burst:"))
                        .and_then(|n| n.parse::<usize>().ok())
                        .unwrap_or(0);
                    for seq in 0..count {
                        let update = format!(
                            "{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"acp_1\",\"seq\":{seq},\"text\":\"chunk-payload\"}}}}\n"
                        );
                        if peer_out.write_all(update.as_bytes()).await.is_err() {
                            return None;
                        }
                    }
                    Some((
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } }),
                        true,
                    ))
                }
                _ => None,
            }
        }
        VendorTransport::ClaudeStream => match msg["type"].as_str() {
            Some("control_request") => Some((
                json!({
                    "type": "control_response",
                    "response": { "subtype": "success", "request_id": msg["request_id"], "response": {} }
                }),
                false,
            )),
            Some("user") => Some((
                json!({
                    "type": "result",
                    "subtype": "success",
                    "result": "ok from claude"
                }),
                true,
            )),
            _ => None,
        },
    }
}

fn dummy_spec(args: Vec<String>) -> VendorLaunchSpec {
    VendorLaunchSpec {
        program: "mock-cli".to_owned(),
        args,
        env: vec![("SECRET_TOKEN".to_owned(), "never-emit".to_owned())],
        clear_env: true,
    }
}

#[tokio::test]
async fn acp_and_claude_spawn_via_runtime_emit_no_kernel_events() {
    for (transport, args) in [
        (VendorTransport::Acp, vec!["acp".to_owned()]),
        (
            VendorTransport::ClaudeStream,
            vec!["--session-id".to_owned(), "cl_1".to_owned()],
        ),
    ] {
        let host = Arc::new(MockRuntimeHost::new(transport));
        let client = SessionClient::spawn_via_runtime(
            Arc::clone(&host) as Arc<dyn Host>,
            transport,
            &dummy_spec(args),
            Path::new("/tmp"),
            vec!["sandbox".to_owned()],
        )
        .await
        .unwrap();
        client.initialize().await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let fut = client
            .submit_prompt("acp_1", PromptInput { text: "hi", images: &[] }, tx)
            .await
            .unwrap();
        let res = fut.await.unwrap();
        assert!(res.is_object());
        client.kill().await.unwrap();
        assert!(
            host.events.lock().unwrap().is_empty(),
            "process I/O must never emit kernel events"
        );
    }
}

#[tokio::test]
async fn cli_exit_between_turns_fails_next_request_for_acp_and_claude() {
    for (transport, args) in [
        (VendorTransport::Acp, vec!["acp".to_owned()]),
        (
            VendorTransport::ClaudeStream,
            vec!["--session-id".to_owned(), "cl_exit".to_owned()],
        ),
    ] {
        let host = Arc::new(MockRuntimeHost::new(transport));
        host.exit_after_first_prompt.store(true, Ordering::SeqCst);
        let client = SessionClient::spawn_via_runtime(
            Arc::clone(&host) as Arc<dyn Host>,
            transport,
            &dummy_spec(args),
            Path::new("/tmp"),
            vec!["sandbox".to_owned()],
        )
        .await
        .unwrap();
        client.initialize().await.unwrap();
        let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
        let res1 = client
            .submit_prompt("acp_1", PromptInput { text: "turn 1", images: &[] }, tx1)
            .await
            .unwrap()
            .await
            .unwrap();
        assert!(res1.is_object());
        for _ in 0..40 {
            if host.processes.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        let err = client
            .submit_prompt("acp_1", PromptInput { text: "turn 2", images: &[] }, tx2)
            .await
            .err()
            .expect("second prompt after CLI exit must fail immediately");
        assert!(matches!(err.code.as_str(), "acp_write" | "claude_write"));
    }
}

#[tokio::test]
async fn reader_failure_closes_runtime_process_while_client_is_held() {
    let host = Arc::new(MockRuntimeHost::new(VendorTransport::Acp));
    host.fail_reads.store(true, Ordering::SeqCst);
    let _held_client = SessionClient::spawn_via_runtime(
        Arc::clone(&host) as Arc<dyn Host>,
        VendorTransport::Acp,
        &dummy_spec(vec!["acp".to_owned()]),
        Path::new("/tmp"),
        vec!["sandbox".to_owned()],
    )
    .await
    .unwrap();
    for _ in 0..40 {
        if host.processes.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        host.processes.lock().unwrap().is_empty(),
        "reader failure must close runtime process even while client is still held"
    );
}

#[tokio::test]
async fn ten_thousand_line_turn_through_runtime_process_stream() {
    let host = Arc::new(MockRuntimeHost::new(VendorTransport::Acp));
    let client = SessionClient::spawn_via_runtime(
        Arc::clone(&host) as Arc<dyn Host>,
        VendorTransport::Acp,
        &dummy_spec(vec!["acp".to_owned()]),
        Path::new("/tmp"),
        vec!["sandbox".to_owned()],
    )
    .await
    .unwrap();
    client.initialize().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let started = std::time::Instant::now();
    let fut = client
        .submit_prompt("acp_1", PromptInput { text: "burst:10000", images: &[] }, tx)
        .await
        .unwrap();
    let res = fut.await.unwrap();
    assert_eq!(res["stopReason"], "end_turn");
    let mut received = 0usize;
    while rx.try_recv().is_ok() {
        received += 1;
    }
    let elapsed = started.elapsed();
    assert_eq!(received, 10_000);
    assert!(elapsed < std::time::Duration::from_secs(10));
    eprintln!("acp-providers 10k-line full RuntimeProcessStream turn: {received} updates in {elapsed:?}");
    client.kill().await.unwrap();
    assert!(host.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dropping_client_without_kill_closes_runtime_process() {
    for (transport, args) in [
        (VendorTransport::Acp, vec!["acp".to_owned()]),
        (
            VendorTransport::ClaudeStream,
            vec!["--session-id".to_owned(), "cl_drop".to_owned()],
        ),
    ] {
        let host = Arc::new(MockRuntimeHost::new(transport));
        let client = SessionClient::spawn_via_runtime(
            Arc::clone(&host) as Arc<dyn Host>,
            transport,
            &dummy_spec(args),
            Path::new("/tmp"),
            vec!["sandbox".to_owned()],
        )
        .await
        .unwrap();
        assert_eq!(host.processes.lock().unwrap().len(), 1);
        drop(client);
        for _ in 0..40 {
            if host.processes.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            host.processes.lock().unwrap().is_empty(),
            "dropping client without kill() must close its runtime process"
        );
    }
}
