use tokio::sync::{Notify, OnceCell};
use tokio::time::{Instant, sleep, timeout};

use super::*;

const ROOMS: &str = "service.dyna_rooms";
const INITIAL: &str = "Run the held script and report its result.";
const INTERRUPT: &str = "Keep the script running; tell me when it finishes.";
const OUTPUT: &str = "boxed lifecycle script result";
const WAITING: &str = "I will wait for the boxed script.";
const FINAL: &str = "The boxed script finished.";
const POST_AFTER_STOP: &str = "this script must not post after Stop";
const LIMIT: Duration = Duration::from_secs(12);

const HELD_SCRIPT: &str = r#"
const fs = require('node:fs');
const history = await tools.history({action: 'list', after_seq: 0});
if (!history.ok) throw new Error('The first nested call failed.');
fs.writeFileSync('started', '');
const deadline = Date.now() + 50_000;
while (!fs.existsSync('release')) {
  if (Date.now() >= deadline) throw new Error('Fixture did not release the script.');
  await new Promise(resolve => setTimeout(resolve, 20));
}
if (fs.readFileSync('release', 'utf8') === 'stop') {
  const late = await tools.post({text: 'this script must not post after Stop'});
  fs.writeFileSync('late-result', JSON.stringify(late));
}
return 'boxed lifecycle script result';
"#;

#[derive(Default)]
pub(super) struct Control {
    hold_completion: bool,
    hold_stop: bool,
    waiting_in_sandbox: Notify,
    completion_ready: Notify,
    stop_probe_released: OnceCell<()>,
    stop_probe: Notify,
    release_stop_probe: Notify,
    settled_waiting: Notify,
    settled_final: Notify,
    settled_stopped: Notify,
    settled_count: AtomicUsize,
}

impl Control {
    pub(super) async fn before_shell<'a>(&self, dir: &Path, command: &'a str) -> &'a str {
        if let Some((_, collect)) = command
            .strip_prefix("timeout ")
            .and_then(|command| command.split_once(" && "))
        {
            self.waiting_in_sandbox.notify_one();
            let exit = dir.join("exit");
            while !exit.exists() {
                sleep(Duration::from_millis(20)).await;
            }
            if self.hold_completion {
                self.completion_ready.notify_one();
                std::future::pending::<()>().await;
            }
            return collect;
        }
        command
    }

    pub(super) async fn finish_stop_probe(&self) -> Result<Payload, KernelError> {
        if !self.hold_stop {
            return Err(fixture_error("unexpected stop probe"));
        }
        self.stop_probe_released
            .get_or_init(|| async {
                self.stop_probe.notify_one();
                self.release_stop_probe.notified().await;
            })
            .await;
        Payload::json(&InvokeToolRes {
            ok: true,
            summary: String::new(),
            output: "gone\n".to_owned(),
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: Some(0),
        })
    }

    pub(super) fn answer(&self, req: &CompleteReq) -> Result<&'static str, KernelError> {
        let result =
            req.messages.iter().rev().find(|m| {
                m.content.contains("moved to the background") || m.content.contains(OUTPUT)
            });
        let result =
            result.ok_or_else(|| fixture_error("mock model did not get a script result"))?;
        Ok(if result.content.contains(OUTPUT) {
            FINAL
        } else {
            WAITING
        })
    }

    pub(super) fn on_settled(&self, event: Value) {
        self.settled_count.fetch_add(1, Ordering::SeqCst);
        if event["outcome"] == "stopped" {
            self.settled_stopped.notify_one();
        }
        match event["final_text"].as_str() {
            Some(WAITING) => self.settled_waiting.notify_one(),
            Some(FINAL) => self.settled_final.notify_one(),
            _ => {}
        }
    }
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

impl Mounted {
    fn control(&self) -> TestResult<&Control> {
        self.fixture
            .lifecycle
            .as_ref()
            .ok_or_else(|| "missing lifecycle fixture".into())
    }

    async fn dm(&self, text: &str) -> TestResult {
        let _: Value = call(
            &self.host.kernel,
            ROOMS,
            "owner_dm",
            json!({
                "room_id": self.room_id, "session_id": self.session_id, "text": text,
            }),
        )
        .await?;
        Ok(())
    }

    async fn ready(&self) -> TestResult {
        timeout(LIMIT, self.control()?.waiting_in_sandbox.notified()).await?;
        wait_file(&self.fixture.workspace.join("started")).await?;
        let row = self.row().await?;
        assert_eq!(row["state"], "running");
        assert_eq!(row["background"], false);
        assert_eq!(row["session_id"], self.session_id);
        Ok(())
    }

    fn id(&self) -> TestResult<&str> {
        self.fixture
            .job_id
            .get()
            .map(String::as_str)
            .ok_or_else(|| "missing boxed job ID".into())
    }

    async fn row(&self) -> TestResult<Value> {
        let row: KvGetRes = call(
            &self.host.kernel,
            services::STORAGE,
            "kv_get",
            json!({
                "namespace": NAMESPACE, "key": job_key(self.id()?),
            }),
        )
        .await?;
        row.value.ok_or_else(|| "missing boxed job row".into())
    }

    async fn feed(&self) -> TestResult<Vec<Value>> {
        Ok(call(
            &self.host.kernel,
            ROOMS,
            "read_feed",
            json!({"room_id": self.room_id}),
        )
        .await?)
    }

    async fn holds(&self) -> TestResult<Vec<Value>> {
        let response: Value = call(
            &self.host.kernel,
            "service.dyna_responsibilities",
            "list",
            json!({
                "session_id": self.session_id, "kind": "job",
            }),
        )
        .await?;
        response["holds"]
            .as_array()
            .cloned()
            .ok_or_else(|| "missing job holds".into())
    }

    async fn poll(&self) -> TestResult {
        self.host
            .kernel
            .emit(
                dyna_jobs::manifest::TOPIC_POLL,
                Payload::json(&json!({"job_id": self.id()?}))?,
            )
            .await?;
        Ok(())
    }

    async fn after_handoff(&self, sender: Option<&str>) -> TestResult {
        let row = self.row().await?;
        assert_eq!(row["state"], "running");
        assert_eq!(row["background"], true);
        assert_eq!(row["woken"], false);
        let holds = self.holds().await?;
        assert_eq!(holds.len(), 1);
        assert_eq!(holds[0]["id"], self.id()?);
        let expected = sender.map_or_else(
            || "moved to the background".to_owned(),
            |name| format!("{name} sent you a message"),
        );
        self.assert_tool_output(|out| {
            out.contains(&expected) && out.contains("moved to the background")
        })
        .await?;
        assert!(
            !self
                .feed()
                .await?
                .iter()
                .any(|entry| entry["from"]["session"] == self.session_id)
        );
        Ok(())
    }

    async fn assert_tool_output(&self, matches_output: impl Fn(&str) -> bool) -> TestResult {
        let events: Value = call(
            &self.host.kernel,
            services::SESSION,
            "get_events",
            json!({"session_id": self.session_id}),
        )
        .await?;
        assert!(
            events["events"]
                .as_array()
                .ok_or("missing session events")?
                .iter()
                .any(|event| {
                    event["kind"] == "tool_result"
                        && event["payload"]["result"]["output"]
                            .as_str()
                            .is_some_and(&matches_output)
                })
        );
        Ok(())
    }

    async fn after_completion(&self) -> TestResult {
        timeout(LIMIT, self.control()?.settled_final.notified()).await?;
        timeout(LIMIT, async {
            loop {
                let row = self.row().await?;
                assert_eq!(row["state"], "done");
                if row["woken"] == true {
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        assert!(self.holds().await?.is_empty());
        let feed = self.feed().await?;
        let id = self.id()?;
        let notices: Vec<_> = feed
            .iter()
            .filter(|entry| entry["notice_kind"]["id"] == id)
            .collect();
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0]["post"]["text"]
                .as_str()
                .is_some_and(|text| text.contains(OUTPUT))
        );
        let dm = json!({"kind": "dm", "session": self.session_id});
        let replies: Vec<_> = feed
            .iter()
            .filter(|entry| {
                entry["from"]["session"] == self.session_id && entry["post"]["home"] == dm
            })
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["post"]["text"], FINAL);
        Ok(())
    }
}

async fn wait_file(path: &Path) -> TestResult {
    timeout(LIMIT, async {
        while !path.is_file() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn mounted_boxed_script_hands_off_at_30_seconds_and_replies_once() -> TestResult {
    let mounted = mount(HELD_SCRIPT, Some(Control::default())).await?;
    let start = Instant::now();
    mounted.dm(INITIAL).await?;
    mounted.ready().await?;
    timeout(
        Duration::from_secs(40),
        mounted.control()?.settled_waiting.notified(),
    )
    .await?;
    assert!(start.elapsed() >= Duration::from_secs(30));
    assert!(start.elapsed() < Duration::from_secs(45));
    mounted.after_handoff(None).await?;
    std::fs::write(mounted.fixture.workspace.join("release"), "finish")?;
    mounted.after_completion().await?;
    assert_eq!(mounted.control()?.settled_count.load(Ordering::SeqCst), 2);
    mounted.host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn mounted_boxed_owner_message_brings_the_job_to_the_background_before_deadline() -> TestResult
{
    let mounted = mount(HELD_SCRIPT, Some(Control::default())).await?;
    mounted.dm(INITIAL).await?;
    mounted.ready().await?;
    mounted.dm(INTERRUPT).await?;
    timeout(
        Duration::from_secs(8),
        mounted.control()?.settled_waiting.notified(),
    )
    .await?;
    mounted.after_handoff(Some("The owner")).await?;
    std::fs::write(mounted.fixture.workspace.join("release"), "finish")?;
    mounted.after_completion().await?;
    mounted.host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn mounted_boxed_ancestor_message_races_with_finished_node_and_replies_once() -> TestResult {
    let mut mounted = mount(
        HELD_SCRIPT,
        Some(Control {
            hold_completion: true,
            ..Control::default()
        }),
    )
    .await?;
    let root = mounted.session_id.clone();
    for name in ["lead", "worker"] {
        mounted.session_id = mounted.start_child(name, &mounted.session_id).await?;
    }
    mounted.dm(INITIAL).await?;
    mounted.ready().await?;
    std::fs::write(mounted.fixture.workspace.join("release"), "finish")?;
    timeout(LIMIT, mounted.control()?.completion_ready.notified()).await?;
    let post: InvokeToolRes = call(
        &mounted.host.kernel,
        services::TOOLS,
        "invoke",
        json!(InvokeToolReq {
            session_id: root,
            tool_name: "post".to_owned(),
            arguments: json!({"text": INTERRUPT, "mentions": ["@worker"]}),
            host_only: false,
        }),
    )
    .await?;
    assert!(post.ok, "{}", post.output);
    timeout(
        Duration::from_secs(8),
        mounted.control()?.settled_waiting.notified(),
    )
    .await?;
    let (first, second) = tokio::join!(mounted.poll(), mounted.poll());
    first?;
    second?;
    mounted.after_completion().await?;
    mounted
        .assert_tool_output(|out| out.contains("above you") && out.contains("sent you a message"))
        .await?;
    mounted.host.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn mounted_boxed_stop_revokes_before_a_late_call_even_if_node_is_still_running() -> TestResult
{
    let mounted = mount(
        HELD_SCRIPT,
        Some(Control {
            hold_stop: true,
            ..Control::default()
        }),
    )
    .await?;
    mounted.dm(INITIAL).await?;
    mounted.ready().await?;
    let control = mounted.control()?;
    let cancel = call::<Value>(
        &mounted.host.kernel,
        services::RUNTIMES,
        "cancel_turn",
        json!({
            "session_id": mounted.session_id,
        }),
    );
    let probe = async {
        timeout(LIMIT, control.stop_probe.notified()).await?;
        assert_eq!(mounted.row().await?["state"], "stopping");
        std::fs::write(mounted.fixture.workspace.join("release"), "stop")?;
        let late_result = mounted.fixture.workspace.join("late-result");
        wait_file(&late_result).await?;
        let exit = mounted.fixture.workspace.join(mounted.id()?).join("exit");
        wait_file(&exit).await?;
        let late: Value = serde_json::from_slice(&std::fs::read(late_result)?)?;
        assert_eq!(
            late,
            json!({"ok": false, "code": "boxed_tools_http", "summary": "Boxed tools returned HTTP 401."})
        );
        control.release_stop_probe.notify_one();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (cancelled, probe) = timeout(LIMIT, async { tokio::join!(cancel, probe) }).await?;
    cancelled?;
    probe?;
    timeout(LIMIT, control.settled_stopped.notified()).await?;
    timeout(LIMIT, async {
        loop {
            if mounted.row().await?["state"] == "cancelled" {
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let row = mounted.row().await?;
    assert_eq!(row["background"], false);
    assert_eq!(row["woken"], false);
    assert_eq!(row["cause"], "cancelled");
    assert!(mounted.holds().await?.is_empty());
    assert_eq!(mounted.fixture.model_calls.load(Ordering::SeqCst), 1);
    let id = mounted.id()?;
    assert!(!mounted.feed().await?.iter().any(|entry| {
        entry["notice_kind"]["id"] == id || entry["post"]["text"] == POST_AFTER_STOP
    }));
    mounted.host.shutdown().await;
    Ok(())
}
