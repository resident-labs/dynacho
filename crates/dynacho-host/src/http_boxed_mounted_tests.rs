use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;
use dyna_accounts_contracts::{ACCOUNTS_SERVICE, REGISTER_PROVIDER, UPSERT_ACCOUNT};
use dyna_jobs::manifest::{NAMESPACE, job_key};
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ToolCall};
use nacho_contracts::runtime::{
    METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS, SandboxEnsureReq,
    SandboxEnsureRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::KvGetRes;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, PluginInstance};
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;
use tokio::process::Command;

use super::{
    DynachoHost, HostFileConfig, Payload, ResolvedConfig, ServeArgs, Value, build_box_router, json,
};

#[path = "http_boxed_mounted_tests/lifecycle.rs"]
mod lifecycle;
#[path = "http_boxed_mounted_tests/profiles.rs"]
mod profiles;
#[path = "http_boxed_mounted_tests/requests.rs"]
mod requests;

const MOCK: &str = "test.boxed-codemode";
const MODEL: &str = "service.test_boxed_codemode_model";
const SANDBOX: &str = "service.test_boxed_codemode_sandbox";
const RUNTIME: &str = "boxed-test-sandbox";
const PROMPT: &str = "Read this input from the boxed history fixture.";
const JOB_PREFIX: &str = "/tmp/dyna-jobs/";
const SCRIPT: &str = r#"
const found = await tools.search('history');
const schema = await tools.describe('history');
const page = await tools.history({action: 'list', after_seq: 0, seq: null, offset: null});
const message = JSON.parse(page.output).items.find(item => item.kind === 'user_message');
const read = await tools.history({action: 'read', after_seq: null, seq: message.seq, offset: 0});
const recursive = await tools.code_exec({code: 'return 42;', description: 'Must not recurse'});
const registered_shell = await tools.describe('run_command');
const shell = await tools.run_command({command: 'printf not-dispatched', description: 'Must not create a second job'});
const helper_stdout = run_command('printf inline-shell').stdout;
const turn_ending = await tools.post({text: 'invalid turn-ending post', end_turn: true});
return {
  found: found.some(tool => tool.name === 'history'),
  schema: schema.inputSchema.properties.action.type,
  input: JSON.parse(read.output).text,
  recursive,
  registered_shell,
  shell,
  helper_stdout,
  turn_ending,
};
"#;

struct Fixture {
    workspace: PathBuf,
    job_id: OnceLock<String>,
    bearer: OnceLock<String>,
    launcher: OnceLock<String>,
    model_calls: AtomicUsize,
    script: &'static str,
    lifecycle: Option<lifecycle::Control>,
    profile: Option<profiles::Control>,
}

async fn capture_bearer(State(fixture): State<Arc<Fixture>>, req: Request, next: Next) -> Response {
    if let Some(bearer) = req
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    {
        let _ = fixture.bearer.set(bearer.to_owned());
    }
    next.run(req).await
}

fn fixture_error(message: &str) -> KernelError {
    KernelError::plugin("boxed_fixture", message)
}

impl Fixture {
    fn track_job_command<'a>(
        &self,
        command: &'a str,
        bootstrap: bool,
    ) -> Result<&'a str, KernelError> {
        let (_, path) = command
            .split_once(JOB_PREFIX)
            .ok_or_else(|| fixture_error("missing job path"))?;
        let id = path.split(['/', '\'']).next().unwrap_or_default();
        assert!(!id.is_empty() && id.bytes().all(|ch| ch.is_ascii_alphanumeric()));
        if bootstrap {
            assert!(self.job_id.set(id.to_owned()).is_ok());
        } else {
            assert!(self.job_id.get().is_some_and(|job| job == id));
            if command.contains("setsid sh -c") {
                assert!(self.launcher.set(command.to_owned()).is_ok());
            }
        }
        Ok(id)
    }

    async fn shell(&self, req: InvokeToolReq) -> Result<Payload, KernelError> {
        assert_eq!(req.tool_name, "run_command");
        assert!(!req.host_only);
        let command = req.arguments["command"]
            .as_str()
            .ok_or_else(|| fixture_error("missing command"))?;
        let bootstrap = command.starts_with("node -e ");
        let id = self.track_job_command(command, bootstrap)?;
        if command.contains("kill -KILL") {
            let control = self
                .lifecycle
                .as_ref()
                .ok_or_else(|| fixture_error("unexpected stop probe"))?;
            return control.finish_stop_probe().await;
        }
        let launch = command.contains("setsid sh -c");
        let command = command.replace(JOB_PREFIX, &format!("{}/", self.workspace.display()));
        let output = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&self.workspace)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.workspace)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|_| fixture_error("could not execute a fixture command"))?;
        let stdout = String::from_utf8(output.stdout).unwrap_or_default();
        if launch && let Some(control) = &self.lifecycle {
            control.after_launch(&stdout).await;
        }
        if bootstrap && output.status.success() {
            let (socket_name, digest) = stdout
                .split_once(' ')
                .ok_or_else(|| fixture_error("missing socket name or digest"))?;
            assert_eq!(digest.len(), 64);
            let dir = self.workspace.join(id);
            assert!(dir.join(socket_name).exists());
            assert_eq!(
                std::fs::read_dir(dir)
                    .map_err(|_| fixture_error("missing job directory"))?
                    .count(),
                1
            );
        }
        Payload::json(&InvokeToolRes {
            ok: output.status.success(),
            summary: String::new(),
            output: stdout,
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: output.status.code(),
        })
    }

    async fn complete(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: CompleteReq = input.parse_json()?;
        let call = self.model_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(profile) = &self.profile {
            return profile.complete(req, call).await;
        }
        let code = req
            .tools
            .iter()
            .find(|tool| tool.name == "code_exec")
            .ok_or_else(|| fixture_error("missing code_exec declaration"))?;
        assert!(code.description.contains("- history:"));
        assert!(code.description.contains("tools.describe"));
        let (tool_calls, content, finish_reason) = if call == 0 {
            (
                vec![ToolCall {
                    id: "boxed-script".to_owned(),
                    name: "code_exec".to_owned(),
                    arguments:
                        json!({"code": self.script, "description": "Run boxed fixture script"})
                            .to_string(),
                }],
                "",
                "tool_calls",
            )
        } else if let Some(control) = &self.lifecycle {
            (Vec::new(), control.answer(&req)?, "stop")
        } else {
            assert_eq!(call, 1);
            (Vec::new(), "Boxed script finished.", "stop")
        };
        Payload::json(&CompleteRes {
            content: content.to_owned(),
            tool_calls,
            finish_reason: finish_reason.to_owned(),
            usage: None,
        })
    }
}

impl PluginInstance for Fixture {
    fn describe(&self) -> Manifest {
        Manifest {
            id: MOCK.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![MODEL.to_owned(), SANDBOX.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(MODEL)?;
            ctx.provide_service(SANDBOX)?;
            if self.lifecycle.is_some() || self.profile.is_some() {
                ctx.subscribe(dyna_rooms::TOPIC_SESSION_TURN_SETTLED)?;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match (service, method) {
                (MODEL, "complete") => self.complete(input).await,
                (SANDBOX, METHOD_SANDBOX_LIST_TOOLS) => Payload::json(&json!({"tools": []})),
                (SANDBOX, METHOD_SANDBOX_ENSURE) => {
                    let req: SandboxEnsureReq = input.parse_json()?;
                    Payload::json(&SandboxEnsureRes {
                        session_id: req.session_id,
                        runtime_id: RUNTIME.to_owned(),
                        ready: true,
                        instance_id: self
                            .profile
                            .as_ref()
                            .is_none_or(profiles::Control::ensure_has_box)
                            .then(|| "fixture-linux-box".to_owned()),
                        detail: None,
                    })
                }
                (SANDBOX, METHOD_SANDBOX_INVOKE_TOOL) => self.shell(input.parse_json()?).await,
                _ => Err(KernelError::plugin(
                    "unexpected_fixture_call",
                    format!("{service}/{method}"),
                )),
            }
        })
    }

    fn on_event<'a>(&'a self, _: &'a str, data: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if let Some(control) = &self.lifecycle {
                control.on_settled(data.parse_json()?);
            }
            if let Some(profile) = &self.profile {
                profile.on_settled(data.parse_json()?);
            }
            Ok(())
        })
    }
}

async fn call<T: DeserializeOwned>(
    kernel: &Kernel,
    service: &str,
    method: &str,
    body: Value,
) -> Result<T, KernelError> {
    kernel
        .call_service(service, method, Payload::json(&body)?)
        .await
        .map_err(|_| fixture_error(&format!("{service}/{method} failed")))?
        .parse_json()
        .map_err(|_| fixture_error(&format!("invalid {service}/{method} response")))
}

async fn setup(host: &DynachoHost, fixture: Arc<Fixture>) -> Result<(String, String), KernelError> {
    let kernel = &host.kernel;
    kernel.register_plugin(fixture, Payload::empty()).await?;
    let _: Value = call(kernel, services::RUNTIMES, "register", json!({"target": {
        "id": RUNTIME, "plugin_id": MOCK, "service": SANDBOX,
        "label": "Fixture sandbox", "icon": "", "description": "Test Linux box", "readiness": "ready"
    }})).await?;
    kernel.call_service(ACCOUNTS_SERVICE, REGISTER_PROVIDER, Payload::json(&json!({
        "plugin_id": MOCK, "provider": {"id": "boxed-fixture", "name": "Fixture provider", "icon": "", "service": MODEL}
    }))?).await?;
    kernel.call_service(ACCOUNTS_SERVICE, UPSERT_ACCOUNT, Payload::json(&json!({
        "id": "boxed-account", "provider_id": "boxed-fixture", "label": "Fixture account", "identity": "boxed@local.test", "state": "active"
    }))?).await?;
    let _: Value = call(
        kernel,
        dyna_profiles::SERVICE,
        "create",
        json!({
            "profile": {"name": "boxed", "provider": "boxed-fixture", "model": "mock"}
        }),
    )
    .await?;
    let room: Value = call(
        kernel,
        "service.dyna_rooms",
        "create_room",
        json!({
            "id": "research.lab", "name": "boxed-codemode", "root_profile": "boxed", "runtime": RUNTIME
        }),
    )
    .await?;
    Ok((
        room["room"]["id"]
            .as_str()
            .ok_or_else(|| fixture_error("missing room ID"))?
            .to_owned(),
        room["root_session"]["id"]
            .as_str()
            .ok_or_else(|| fixture_error("missing root session ID"))?
            .to_owned(),
    ))
}

async fn assert_boxed_run(
    host: &DynachoHost,
    fixture: &Fixture,
    session_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let id = fixture.job_id.get().ok_or("fixture did not launch a job")?;
    let bearer = fixture
        .bearer
        .get()
        .ok_or("fixture did not capture a credential")?
        .as_str();
    assert_eq!(bearer.len(), 64);
    assert!(
        !fixture
            .launcher
            .get()
            .ok_or("missing launcher")?
            .contains(bearer),
        "launcher contains credential"
    );
    let row: KvGetRes = call(
        &host.kernel,
        services::STORAGE,
        "kv_get",
        json!({
            "namespace": NAMESPACE, "key": job_key(id)
        }),
    )
    .await?;
    let row = row.value.ok_or("missing job row")?;
    assert!(
        !row.to_string().contains(bearer),
        "credential appeared in the job row"
    );
    assert_eq!(row["session_id"], session_id);
    assert_eq!(row["state"], "done");
    assert_eq!(row["command"], SCRIPT);
    let events: Value = call(
        &host.kernel,
        services::SESSION,
        "get_events",
        json!({"session_id": session_id}),
    )
    .await?;
    assert!(
        !events.to_string().contains(bearer),
        "credential appeared in session events"
    );
    assert!(
        events["events"]
            .as_array()
            .ok_or("missing session events")?
            .iter()
            .any(|event| {
                event["kind"] == "tool_result"
                    && event["payload"]["result"]["output"]
                        .as_str()
                        .is_some_and(|out| out.contains("tool_excluded"))
            })
    );
    assert_sandbox_artifacts(&fixture.workspace.join(id), bearer)
}

fn assert_sandbox_artifacts(dir: &Path, bearer: &str) -> Result<(), Box<dyn std::error::Error>> {
    for entry in std::fs::read_dir(dir)? {
        assert_ne!(
            entry?.path().extension(),
            Some(std::ffi::OsStr::new("sock"))
        );
    }
    assert!(!dir.join("tools.bearer").exists());
    for name in ["cmd.sh", "code.cjs", "out"] {
        let text = std::fs::read_to_string(dir.join(name))?;
        assert!(!text.contains(bearer), "credential appeared in {name}");
    }
    let raw = std::fs::read_to_string(dir.join("out"))?;
    let result: Value =
        serde_json::from_str(&raw).map_err(|_| "script did not return a JSON result")?;
    assert_script_result(&result);
    Ok(())
}

fn assert_script_result(result: &Value) {
    assert_eq!(result["found"], true);
    assert_eq!(result["schema"], "string");
    assert_eq!(result["input"], PROMPT);
    assert_eq!(result["recursive"]["ok"], false);
    assert_eq!(result["recursive"]["code"], "tool_excluded");
    assert!(result["recursive"]["summary"].is_string());
    assert_eq!(result["registered_shell"]["code"], "tool_unavailable");
    assert_eq!(result["shell"]["ok"], false);
    assert_eq!(result["shell"]["code"], "tool_excluded");
    assert_eq!(result["helper_stdout"], "inline-shell");
    assert_eq!(
        result["turn_ending"],
        json!({
            "ok": false,
            "code": "tool_excluded",
            "summary": "post cannot end the enclosing script's turn"
        })
    );
}

struct Mounted {
    host: DynachoHost,
    fixture: Arc<Fixture>,
    room_id: String,
    session_id: String,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    _data: tempfile::TempDir,
}

impl Mounted {
    async fn run_turn_for(&self, session_id: &str, prompt: &str) -> Result<TurnRes, KernelError> {
        call(
            &self.host.kernel,
            services::RUNTIMES,
            "run_turn",
            json!({
                "session_id": session_id, "prompt": prompt,
                "model_config": {"provider": dyna_profiles::SERVICE, "model": "boxed"}
            }),
        )
        .await
    }

    async fn start_child(&self, name: &str, parent: &str) -> Result<String, KernelError> {
        let created: Value = call(&self.host.kernel, "service.dyna_rooms", "owner_start_session", json!({
            "room_id": self.room_id, "name": name, "parent": parent, "profile": "boxed", "runtime": RUNTIME,
        })).await?;
        created["session"]["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| fixture_error("missing child session ID"))
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn mount(
    script: &'static str,
    control: Option<lifecycle::Control>,
) -> Result<Mounted, Box<dyn std::error::Error>> {
    mount_fixture(script, control, None).await
}

async fn mount_fixture(
    script: &'static str,
    control: Option<lifecycle::Control>,
    profile: Option<profiles::Control>,
) -> Result<Mounted, Box<dyn std::error::Error>> {
    let data = tempfile::tempdir()?;
    let workspace = data.path().join("sandbox");
    std::fs::create_dir(&workspace)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let args = ServeArgs {
        data_dir: Some(data.path().to_owned()),
        no_tunnel: true,
        ..ServeArgs::default()
    };
    let mut file = HostFileConfig::default();
    file.host.git_bind = Some(address.to_string());
    if profile.as_ref().is_none_or(|profile| profile.bridge) {
        file.plugins.agent_cli.boxed_mcp_base_url = Some(format!("http://{address}"));
    }
    if let Some(script) = profile.as_ref().and_then(|profile| profile.fake_cli) {
        use std::os::unix::fs::PermissionsExt;
        let binary = data.path().join("fake-acp");
        std::fs::write(&binary, script)?;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700))?;
        file.plugins.agent_cli.agy_binary = Some(binary.clone());
        file.plugins.agent_cli.vibe_binary = Some(binary);
    }
    let config = ResolvedConfig::resolve(&args, file, None)?;
    if let Some(profile) = &profile {
        profile.seed_storage(&config.nacho_db_path).await?;
    }
    let host = DynachoHost::boot(&config).await?;
    let fixture = Arc::new(Fixture {
        workspace,
        job_id: OnceLock::new(),
        bearer: OnceLock::new(),
        launcher: OnceLock::new(),
        model_calls: AtomicUsize::new(0),
        script,
        lifecycle: control,
        profile,
    });
    let router = build_box_router(&host).layer(middleware::from_fn_with_state(
        Arc::clone(&fixture),
        capture_bearer,
    ));
    let (room_id, session_id) = setup(&host, Arc::clone(&fixture)).await?;
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(Mounted {
        host,
        fixture,
        room_id,
        session_id,
        server,
        _data: data,
    })
}

#[tokio::test]
async fn mounted_boxed_script_discovers_and_calls_session_tools_without_leaking_its_bearer()
-> Result<(), Box<dyn std::error::Error>> {
    let mounted = mount(SCRIPT, None).await?;
    let Mounted {
        host,
        fixture,
        room_id,
        session_id,
        ..
    } = &mounted;
    let turn: TurnRes = tokio::time::timeout(
        Duration::from_secs(20),
        mounted.run_turn_for(session_id, PROMPT),
    )
    .await??;
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    assert_eq!(fixture.model_calls.load(Ordering::SeqCst), 2);
    assert_boxed_run(host, fixture, session_id).await?;
    let feed: Vec<Value> = call(
        &host.kernel,
        "service.dyna_rooms",
        "read_feed",
        json!({"room_id": room_id}),
    )
    .await?;
    assert!(
        !feed
            .iter()
            .any(|entry| entry["post"]["text"] == "invalid turn-ending post")
    );
    host.shutdown().await;
    Ok(())
}
