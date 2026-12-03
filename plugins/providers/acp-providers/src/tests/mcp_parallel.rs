use tokio::sync::Notify;

use super::*;

struct HeldShell {
    host: FakeHost,
    entered: Notify,
    release: Notify,
}

impl Host for HeldShell {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            if service == TOOLS_SERVICE && method == "invoke" && input["tool_name"] == "run_command"
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.host.call(service, method, input).await
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.host.emit(topic, data)
    }
}

#[tokio::test]
async fn mcp_pr_finishes_while_same_session_shell_invoke_is_waiting() {
    let host = Arc::new(HeldShell {
        host: FakeHost::new(),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let registry = Arc::new(McpRegistry::default());
    let auth = make_mcp_auth();
    let in_flight = Arc::clone(&auth.in_flight);
    registry.insert("parallel".to_owned(), auth);
    let server = mcp::spawn_server("127.0.0.1:0", Arc::clone(&host), Arc::clone(&registry))
        .await
        .unwrap();
    let url = format!("http://{}/mcp/parallel/sandbox", server.addr);
    let telemetry = registry.session_telemetry("parallel").unwrap();
    let probe = async {
        let (shell, ()) = tokio::join!(
            post_mcp(
                &url,
                "secret123",
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "run_command", "arguments": {"command": "echo ready"}}
                })
            ),
            async {
                host.entered.notified().await;
                assert_eq!(in_flight.load(Ordering::SeqCst), 1);
                let (status, pr) = post_mcp(
                    &url,
                    "secret123",
                    json!({
                        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                        "params": {"name": "pr", "arguments": {"action": "status"}}
                    }),
                )
                .await;
                assert_eq!(status, 200);
                assert_eq!(pr["id"], 2);
                assert_eq!(pr["result"]["isError"], false);
                let timing = telemetry.lock().unwrap().pop_front().unwrap();
                assert_eq!(timing.name, "pr");
                assert_eq!(in_flight.load(Ordering::SeqCst), 1);
                host.release.notify_one();
            }
        );
        assert_eq!(shell.0, 200);
        assert_eq!(shell.1["id"], 1);
        assert_eq!(shell.1["result"]["isError"], false);
        let timing = telemetry.lock().unwrap().pop_front().unwrap();
        assert_eq!(timing.name, "run_command");
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);
    };
    tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .expect("PR must finish before the held shell invocation is released");
}
