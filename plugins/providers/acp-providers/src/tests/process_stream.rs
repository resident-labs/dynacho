use std::collections::HashMap;
use std::path::Path;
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
use crate::manifest::ID;
use crate::vendor::{VendorLaunchSpec, VendorTransport};

struct MockProcess {
    owner: String,
    to_peer: AsyncMutex<Option<DuplexStream>>,
    from_peer: AsyncMutex<DuplexStream>,
}

struct MockRuntimeHost {
    processes: Mutex<HashMap<String, Arc<MockProcess>>>,
    events: Mutex<Vec<String>>,
    transport: VendorTransport,
}

impl MockRuntimeHost {
    fn new(transport: VendorTransport) -> Self {
        Self {
            processes: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            transport,
        }
    }

    fn spawn_peer(&self, req: ProcessSpawnReq) -> Result<Value, HostError> {
        assert_eq!(req.owner, ID);
        let (to_peer, peer_in) = tokio::io::duplex(64 * 1024);
        let (peer_out, from_peer) = tokio::io::duplex(64 * 1024);
        let transport = self.transport;
        tokio::spawn(async move {
            run_mock_peer(transport, peer_in, peer_out).await;
        });
        let pid = "0123456789abcdef0123456789abcdef".to_owned();
        let proc = Arc::new(MockProcess {
            owner: req.owner,
            to_peer: AsyncMutex::new(Some(to_peer)),
            from_peer: AsyncMutex::new(from_peer),
        });
        self.processes
            .lock()
            .unwrap()
            .insert(pid.clone(), proc);
        encode(&ProcessSpawnRes { process_id: pid })
    }

    fn lookup(&self, pid: &str, owner: &str) -> Result<Arc<MockProcess>, HostError> {
        self.processes
            .lock()
            .unwrap()
            .get(pid)
            .filter(|p| p.owner == owner)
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
                METHOD_PROCESS_WRITE => {
                    let req: ProcessWriteReq = decode(input)?;
                    let proc = self.lookup(&req.process_id, &req.owner)?;
                    let mut guard = proc.to_peer.lock().await;
                    if !req.data_base64.is_empty() {
                        let bytes = STANDARD.decode(&req.data_base64).unwrap();
                        if let Some(w) = guard.as_mut() {
                            w.write_all(&bytes).await.unwrap();
                        }
                    }
                    if req.eof {
                        *guard = None;
                    }
                    Ok(Value::Null)
                }
                METHOD_PROCESS_READ => {
                    let req: ProcessReadReq = decode(input)?;
                    let proc = self.lookup(&req.process_id, &req.owner)?;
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
                METHOD_PROCESS_CLOSE => {
                    let req: ProcessCloseReq = decode(input)?;
                    let _ = self.lookup(&req.process_id, &req.owner)?;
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

async fn run_mock_peer(transport: VendorTransport, peer_in: DuplexStream, mut peer_out: DuplexStream) {
    let mut lines = BufReader::new(peer_in).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let reply = match transport {
            VendorTransport::Acp => {
                let id = msg["id"].clone();
                match msg["method"].as_str() {
                    Some("initialize") => json!({ "jsonrpc": "2.0", "id": id, "result": { "protocolVersion": 1 } }),
                    Some("session/new") => json!({ "jsonrpc": "2.0", "id": id, "result": { "sessionId": "acp_1" } }),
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
                                return;
                            }
                        }
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } })
                    }
                    _ => continue,
                }
            }
            VendorTransport::ClaudeStream => match msg["type"].as_str() {
                Some("control_request") => json!({
                    "type": "control_response",
                    "response": { "subtype": "success", "request_id": msg["request_id"], "response": {} }
                }),
                Some("user") => json!({
                    "type": "result",
                    "subtype": "success",
                    "result": "ok from claude"
                }),
                _ => continue,
            },
        };
        let mut bytes = serde_json::to_vec(&reply).unwrap();
        bytes.push(b'\n');
        if peer_out.write_all(&bytes).await.is_err() {
            break;
        }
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
