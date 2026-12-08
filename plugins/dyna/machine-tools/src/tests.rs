#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dyna_machines_contracts::{
    ExecShellReq, ExecShellRes, ExecStatus, GetMachineReq, GetMachineRes, ListMachinesRes,
    METHOD_EXEC_SHELL, METHOD_GET, METHOD_LIST, MachineRecord, MachineState, MachineView,
    SshProfile,
};
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SessionTreeNode};
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::DynaMachineToolsNativePlugin;
use crate::manifest::{
    ID, MACHINES_SERVICE, METHOD_INVOKE_TOOL, METHOD_LIST_ROOM_ELIGIBILITY,
    METHOD_SET_ROOM_ELIGIBILITY, SERVICE, SESSION_TREE_SERVICE, STORAGE_SERVICE, TOOLS_SERVICE,
    TOPIC_OPS_CLASSIFY,
};
use crate::models::ListRoomEligibilityRes;

const KEY_A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER";

#[derive(Default)]
struct FakeEnv {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    machines: Mutex<Vec<MachineRecord>>,
    sessions: Mutex<BTreeMap<String, SessionTreeNode>>,
    exec_calls: Mutex<Vec<ExecShellReq>>,
    next_exec_res: Mutex<Option<Result<ExecShellRes, (String, String)>>>,
    registered_tools: Mutex<Vec<String>>,
}

impl FakeEnv {
    fn add_session(&self, session_id: &str, room_id: &str, active: bool) {
        self.sessions.lock().unwrap().insert(
            session_id.to_owned(),
            SessionTreeNode {
                session_id: session_id.to_owned(),
                scope_id: room_id.to_owned(),
                active,
                ..SessionTreeNode::default()
            },
        );
    }

    fn add_machine(&self, id: &str, slug: &str, state: MachineState) {
        self.machines.lock().unwrap().push(MachineRecord {
            enrollment_id: id.to_owned(),
            slug: slug.to_owned(),
            label: slug.to_owned(),
            state,
            exec_ssh: SshProfile {
                destination: "100.64.0.10".to_owned(),
                port: 22,
                user: "dyna".to_owned(),
                identity_file: "/etc/dynacho/keys/id_ed25519".to_owned(),
                host_key: KEY_A.to_owned(),
            },
        });
    }
}

struct FakeServices {
    env: Arc<FakeEnv>,
}

impl FakeServices {
    fn handle_storage(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = input.parse_json()?;
                let value = self.env.kv.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                Payload::json(&KvGetRes { value })
            }
            "kv_put" => {
                let req: KvPutReq = input.parse_json()?;
                self.env.kv.lock().unwrap().insert((req.namespace, req.key), req.value);
                Payload::json(&json!({ "ok": true }))
            }
            "kv_delete" => {
                let req: KvDeleteReq = input.parse_json()?;
                self.env.kv.lock().unwrap().remove(&(req.namespace, req.key));
                Payload::json(&json!({ "ok": true }))
            }
            "kv_list" => {
                let req: KvListReq = input.parse_json()?;
                let entries = self
                    .env
                    .kv
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
                    .map(|((_, k), v)| KvEntry {
                        key: k.clone(),
                        value: v.clone(),
                    })
                    .collect();
                Payload::json(&KvListRes { entries })
            }
            _ => Err(KernelError::plugin("unknown_method", format!("{STORAGE_SERVICE}.{method}"))),
        }
    }

    fn handle_machines(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            METHOD_LIST => {
                let machines = self
                    .env
                    .machines
                    .lock()
                    .unwrap()
                    .iter()
                    .cloned()
                    .map(|record| MachineView { record, probe: None })
                    .collect();
                Payload::json(&ListMachinesRes { machines })
            }
            METHOD_GET => {
                let req: GetMachineReq = input.parse_json()?;
                let machine = self
                    .env
                    .machines
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|m| m.enrollment_id == req.enrollment_id)
                    .cloned()
                    .map(|record| MachineView { record, probe: None });
                Payload::json(&GetMachineRes { machine })
            }
            METHOD_EXEC_SHELL => {
                let req: ExecShellReq = input.parse_json()?;
                self.env.exec_calls.lock().unwrap().push(req);
                match self.env.next_exec_res.lock().unwrap().clone() {
                    Some(Ok(res)) => Payload::json(&res),
                    Some(Err((code, msg))) => Err(KernelError::plugin(code, msg)),
                    None => Payload::json(&ExecShellRes {
                        ok: true,
                        exit_code: Some(0),
                        stdout: "secret-stdout\n".to_owned(),
                        stderr: "secret-stderr\n".to_owned(),
                        truncated: false,
                        status: ExecStatus::Done,
                    }),
                }
            }
            _ => Err(KernelError::plugin("unknown_method", format!("{MACHINES_SERVICE}.{method}"))),
        }
    }
}

impl PluginInstance for FakeServices {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.fake-services".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![
                STORAGE_SERVICE.to_owned(),
                MACHINES_SERVICE.to_owned(),
                SESSION_TREE_SERVICE.to_owned(),
                TOOLS_SERVICE.to_owned(),
            ],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for svc in [
                STORAGE_SERVICE,
                MACHINES_SERVICE,
                SESSION_TREE_SERVICE,
                TOOLS_SERVICE,
            ] {
                ctx.provide_service(svc)?;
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
                (STORAGE_SERVICE, m) => self.handle_storage(m, input),
                (MACHINES_SERVICE, m) => self.handle_machines(m, input),
                (SESSION_TREE_SERVICE, METHOD_GET_NODE) => {
                    let req: GetNodeReq = input.parse_json()?;
                    let node = self
                        .env
                        .sessions
                        .lock()
                        .unwrap()
                        .get(&req.session_id)
                        .cloned()
                        .ok_or_else(|| KernelError::plugin("not_found", "session not found"))?;
                    Payload::json(&node)
                }
                (TOOLS_SERVICE, "register_tool") => {
                    let req: Value = input.parse_json()?;
                    if let Some(name) = req["def"]["name"].as_str() {
                        self.env.registered_tools.lock().unwrap().push(name.to_owned());
                    }
                    Payload::json(&json!({ "ok": true }))
                }
                (TOOLS_SERVICE, "unregister_plugin") => {
                    self.env.registered_tools.lock().unwrap().clear();
                    Payload::json(&json!({ "ok": true }))
                }
                _ => Err(KernelError::plugin("unknown_method", format!("{service}.{method}"))),
            }
        })
    }
}

async fn setup() -> (Arc<Kernel>, Arc<FakeEnv>) {
    let env = Arc::new(FakeEnv::default());
    let kernel = Arc::new(Kernel::new());
    kernel
        .register_plugin(Arc::new(FakeServices { env: Arc::clone(&env) }), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(DynaMachineToolsNativePlugin::new()), Payload::empty())
        .await
        .unwrap();
    (kernel, env)
}

async fn call_hostexec(kernel: &Kernel, session_id: &str, arguments: Value) -> InvokeToolRes {
    kernel
        .call_service(
            SERVICE,
            METHOD_INVOKE_TOOL,
            Payload::json(&InvokeToolReq {
                session_id: session_id.to_owned(),
                tool_name: "hostexec".to_owned(),
                arguments,
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn set_eligible(kernel: &Kernel, room_id: &str, enrollment_id: &str) {
    kernel
        .call_service(
            SERVICE,
            METHOD_SET_ROOM_ELIGIBILITY,
            Payload::json(&json!({
                "room_id": room_id,
                "enrollment_id": enrollment_id,
                "eligible": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();
}

async fn emit_classify(kernel: &Kernel, room_id: &str, tool_name: &str, arguments: Value) -> Value {
    kernel
        .emit(
            TOPIC_OPS_CLASSIFY,
            Payload::json(&json!({
                "room_id": room_id,
                "session_id": "s_child",
                "tool_name": tool_name,
                "arguments": arguments,
                "decision": null
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn room_eligibility_and_hostexec_list_filter_machines() {
    let (kernel, env) = setup().await;
    assert_eq!(env.registered_tools.lock().unwrap().as_slice(), ["hostexec"]);
    env.add_session("s_root", "room_1", true);
    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);
    env.add_machine("mch_2", "mac-studio", MachineState::Active);
    env.add_machine("mch_3", "draining-box", MachineState::Draining);

    set_eligible(&kernel, "room_1", "mch_1").await;
    set_eligible(&kernel, "room_1", "mch_3").await;

    let listed: ListRoomEligibilityRes = kernel
        .call_service(
            SERVICE,
            METHOD_LIST_ROOM_ELIGIBILITY,
            Payload::json(&json!({ "room_id": "room_1" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(listed.enrollment_ids, vec!["mch_1", "mch_3"]);

    let res = call_hostexec(&kernel, "s_root", json!({ "action": "list" })).await;
    assert!(res.ok, "{res:?}");
    let body: Value = serde_json::from_str(&res.output).unwrap();
    let machines = body["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0]["enrollment_id"], "mch_1");
    assert!(!res.output.contains("identity_file"));
    assert!(!res.output.contains(KEY_A));
}

#[tokio::test]
async fn classify_gates_eligible_run_and_refuses_ineligible_or_invalid() {
    let (kernel, env) = setup().await;
    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);
    env.add_machine("mch_2", "draining-box", MachineState::Draining);

    let pass_other = emit_classify(&kernel, "room_1", "shell", json!({ "cmd": "ls" })).await;
    assert!(pass_other["decision"].is_null());

    let pass_list = emit_classify(&kernel, "room_1", "hostexec", json!({ "action": "list" })).await;
    assert!(pass_list["decision"].is_null());

    let refused_ineligible = emit_classify(
        &kernel,
        "room_1",
        "hostexec",
        json!({ "action": "run", "machine": "ovh-rise5", "command": "uname" }),
    )
    .await;
    assert_eq!(refused_ineligible["decision"]["refuse"]["code"], "not_eligible");

    let refused_inactive = emit_classify(
        &kernel,
        "room_1",
        "hostexec",
        json!({ "action": "run", "machine": "mch_2", "command": "uname" }),
    )
    .await;
    assert_eq!(refused_inactive["decision"]["refuse"]["code"], "machine_inactive");

    set_eligible(&kernel, "room_1", "mch_1").await;
    let gated = emit_classify(
        &kernel,
        "room_1",
        "hostexec",
        json!({
            "action": "run",
            "machine": "ovh-rise5",
            "command": "uname -a",
            "cwd": "/srv/app"
        }),
    )
    .await;
    let gate = &gated["decision"]["gate"];
    assert_eq!(gate["kind"], "machine.exec.mch_1");
    assert_eq!(gate["class"], "delegated");
    assert_eq!(gate["summary"], "hostexec ovh-rise5 (mch_1)");
    assert_eq!(gate["card"]["title"], "Run command on ovh-rise5");
    assert_eq!(gate["card"]["body"], "");
    assert_eq!(gate["card"]["details"]["target"], "dyna@100.64.0.10:22");
    assert_eq!(gate["card"]["details"]["command"], "uname -a");
    assert_eq!(gate["card"]["details"]["cwd"], "/srv/app");
    let snap: Value = serde_json::from_str(gate["snapshot"].as_str().unwrap()).unwrap();
    assert_eq!(snap["host_key"], KEY_A);
    assert_eq!(snap["destination"], "100.64.0.10");
}

#[tokio::test]
async fn run_executes_directly_and_returns_stdout_stderr_and_exit_code_on_failure() {
    let (kernel, env) = setup().await;
    env.add_session("s_root", "room_1", true);
    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);
    set_eligible(&kernel, "room_1", "mch_1").await;

    let ok_res = call_hostexec(
        &kernel,
        "s_root",
        json!({ "action": "run", "machine": "ovh-rise5", "command": "uname -a" }),
    )
    .await;
    assert!(ok_res.ok, "{ok_res:?}");
    assert_eq!(ok_res.exit_code, Some(0));
    let ok_body: Value = serde_json::from_str(&ok_res.output).unwrap();
    assert_eq!(ok_body["ok"], true);
    assert_eq!(ok_body["status"], "done");
    assert_eq!(ok_body["exit_code"], 0);
    assert_eq!(ok_body["stdout"], "secret-stdout\n");
    assert_eq!(ok_body["stderr"], "secret-stderr\n");

    *env.next_exec_res.lock().unwrap() = Some(Ok(ExecShellRes {
        ok: false,
        exit_code: Some(127),
        stdout: "partial-out\n".to_owned(),
        stderr: "sh: 1: missing-cmd: not found\n".to_owned(),
        truncated: false,
        status: ExecStatus::Failed,
    }));
    let fail_res = call_hostexec(
        &kernel,
        "s_root",
        json!({ "action": "run", "machine": "ovh-rise5", "command": "missing-cmd" }),
    )
    .await;
    assert!(!fail_res.ok, "{fail_res:?}");
    assert_eq!(fail_res.exit_code, Some(127));
    let fail_body: Value = serde_json::from_str(&fail_res.output).unwrap();
    assert_eq!(fail_body["ok"], false);
    assert_eq!(fail_body["status"], "failed");
    assert_eq!(fail_body["exit_code"], 127);
    assert_eq!(fail_body["truncated"], false);
    assert_eq!(fail_body["stdout"], "partial-out\n");
    assert_eq!(fail_body["stderr"], "sh: 1: missing-cmd: not found\n");

    *env.next_exec_res.lock().unwrap() = Some(Err((
        "machine_busy".to_owned(),
        "machine is busy".to_owned(),
    )));
    let busy_res = call_hostexec(
        &kernel,
        "s_root",
        json!({ "action": "run", "machine": "ovh-rise5", "command": "uname -a" }),
    )
    .await;
    assert!(!busy_res.ok);
    assert_eq!(busy_res.summary, "error [machine_busy]");
    assert_eq!(busy_res.output, "machine is busy");

    let def = crate::tool::tool_def();
    assert!(def.description.to_ascii_lowercase().contains("never pass secrets"));
    assert!(!def.description.contains("read_output"));
}

#[tokio::test]
async fn room_settings_slot_renders_machines_and_toggles_eligibility() {
    let (kernel, env) = setup().await;
    let empty_surface: Value = kernel
        .call_service(
            SERVICE,
            "render_ui",
            Payload::json(&json!({ "slot": "room_settings", "room_id": "room_1" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(empty_surface.to_string().contains("No machines enrolled yet."));

    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);
    env.add_machine("mch_2", "mac-studio", MachineState::Draining);
    let surface: Value = kernel
        .call_service(
            SERVICE,
            "render_ui",
            Payload::json(&json!({ "slot": "room_settings", "room_id": "room_1" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let rendered = surface.to_string();
    assert!(rendered.contains("ovh-rise5"));
    assert!(rendered.contains("Draining"));

    let action_res: Value = kernel
        .call_service(
            SERVICE,
            "ui_action",
            Payload::json(&json!({
                "surface_id": "dyna.machine-tools.room-settings",
                "plugin_id": ID,
                "service": SERVICE,
                "action_id": "machine_tools.set_room_eligibility",
                "payload": { "room_id": "room_1", "enrollment_id": "mch_1", "checked": true }
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(action_res["ok"], true);
    let listed: Value = kernel
        .call_service(
            SERVICE,
            METHOD_LIST_ROOM_ELIGIBILITY,
            Payload::json(&json!({ "room_id": "room_1" })).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(listed["enrollment_ids"], json!(["mch_1"]));
}
