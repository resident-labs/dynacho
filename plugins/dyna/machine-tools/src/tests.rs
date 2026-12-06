#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dyna_machines_contracts::{
    ExecShellReq, ExecShellRes, ExecStatus, GetMachineReq, GetMachineRes, ListMachinesRes,
    METHOD_EXEC_SHELL, METHOD_GET, METHOD_LIST, MachineRecord, MachineState, MachineView,
    SshProfile,
};
use dyna_room::types::Principal;
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SessionTreeNode};
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::cache::{CachedOutput, MAX_ENTRIES, OutputCache, TTL};
use crate::manifest::{
    ID, MACHINES_SERVICE, METHOD_EXECUTE_APPROVED, METHOD_INVOKE_TOOL,
    METHOD_LIST_ROOM_ELIGIBILITY, METHOD_SET_ROOM_ELIGIBILITY, OPS_SERVICE, SERVICE,
    SESSION_TREE_SERVICE, STORAGE_SERVICE, TOOLS_SERVICE,
};
use crate::models::ListRoomEligibilityRes;
use crate::DynaMachineToolsNativePlugin;

const KEY_A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER";

#[derive(Default)]
struct FakeEnv {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    machines: Mutex<Vec<MachineRecord>>,
    sessions: Mutex<BTreeMap<String, SessionTreeNode>>,
    ops_submitted: Mutex<Vec<Value>>,
    exec_calls: Mutex<Vec<ExecShellReq>>,
    next_exec_res: Mutex<Option<ExecShellRes>>,
    op_submit_mode: Mutex<String>,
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
                let res = self.env.next_exec_res.lock().unwrap().clone().unwrap_or(ExecShellRes {
                    ok: true,
                    exit_code: Some(0),
                    stdout: "secret-stdout\n".to_owned(),
                    stderr: "secret-stderr\n".to_owned(),
                    truncated: false,
                    status: ExecStatus::Done,
                });
                Payload::json(&res)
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
                OPS_SERVICE.to_owned(),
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
                OPS_SERVICE,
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
                (OPS_SERVICE, "op_submit") => {
                    let req: Value = input.parse_json()?;
                    self.env.ops_submitted.lock().unwrap().push(req);
                    let mode = self.env.op_submit_mode.lock().unwrap().clone();
                    if mode == "machine_busy" {
                        return Payload::json(&json!({
                            "operation": {
                                "id": "op_r1_1",
                                "state": "failed",
                                "result": {
                                    "summary": "machine is busy",
                                    "cause": "machine_busy",
                                    "output": null
                                }
                            }
                        }));
                    }
                    let state = if mode.is_empty() { "pending".to_owned() } else { mode };
                    Payload::json(&json!({
                        "operation": {
                            "id": "op_r1_1",
                            "state": state,
                            "result": null
                        }
                    }))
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

#[test]
fn output_cache_enforces_max_entries_and_ttl() {
    let cache = OutputCache::default();
    let t0 = Instant::now();
    for i in 0..(MAX_ENTRIES + 5) {
        cache.insert_at(
            CachedOutput {
                op_id: format!("op_{i}"),
                requester_session: "s1".to_owned(),
                status: ExecStatus::Done,
                exit_code: Some(0),
                truncated: false,
                stdout: format!("out-{i}"),
                stderr: String::new(),
                inserted_at: t0,
            },
            t0 + Duration::from_secs(i as u64),
        );
    }
    assert!(cache.get_at("op_0", t0 + Duration::from_secs(70)).is_none());
    assert!(cache.get_at("op_4", t0 + Duration::from_secs(70)).is_none());
    assert!(cache.get_at("op_5", t0 + Duration::from_secs(70)).is_some());
    assert!(cache.get_at("op_68", t0 + Duration::from_secs(70)).is_some());
    assert!(
        cache
            .get_at("op_68", t0 + Duration::from_secs(68) + TTL)
            .is_none()
    );
}

#[tokio::test]
async fn room_eligibility_and_hostexec_list_filter_machines() {
    let (kernel, env) = setup().await;
    assert_eq!(env.registered_tools.lock().unwrap().as_slice(), ["hostexec"]);
    env.add_session("s_root", "room_1", true);
    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);
    env.add_machine("mch_2", "mac-studio", MachineState::Active);
    env.add_machine("mch_3", "draining-box", MachineState::Draining);

    for id in ["mch_1", "mch_3"] {
        kernel
            .call_service(
                SERVICE,
                METHOD_SET_ROOM_ELIGIBILITY,
                Payload::json(&json!({
                    "room_id": "room_1",
                    "enrollment_id": id,
                    "eligible": true
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    }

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

    let res: InvokeToolRes = kernel
        .call_service(
            SERVICE,
            METHOD_INVOKE_TOOL,
            Payload::json(&InvokeToolReq {
                session_id: "s_root".to_owned(),
                tool_name: "hostexec".to_owned(),
                arguments: json!({ "action": "list" }),
                parent_call_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(res.ok, "{res:?}");
    let body: Value = serde_json::from_str(&res.output).unwrap();
    let machines = body["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0]["enrollment_id"], "mch_1");
    assert!(!res.output.contains("identity_file"));
    assert!(!res.output.contains(KEY_A));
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

async fn assert_approved_receipt_and_scoped_reads(kernel: &Kernel, args: Value) {
    let receipt: Value = kernel
        .call_service(
            SERVICE,
            METHOD_EXECUTE_APPROVED,
            Payload::json(&json!({
                "op_id": "op_r1_1",
                "kind": "machine.exec.mch_1",
                "room_id": "room_1",
                "actor": Principal::session("s_child"),
                "args": args,
                "requested_by": ID,
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["status"], "done");
    assert_eq!(receipt["exit_code"], 0);
    assert!(receipt.get("stdout").is_none());
    assert!(receipt.get("stderr").is_none());

    let other_read = call_hostexec(
        kernel,
        "s_other",
        json!({ "action": "read_output", "op_id": "op_r1_1" }),
    )
    .await;
    assert!(!other_read.ok);

    let own_read = call_hostexec(
        kernel,
        "s_child",
        json!({ "action": "read_output", "op_id": "op_r1_1" }),
    )
    .await;
    assert!(own_read.ok, "{own_read:?}");
    let out: Value = serde_json::from_str(&own_read.output).unwrap();
    assert_eq!(out["stdout"], "secret-stdout\n");
    assert_eq!(out["stderr"], "secret-stderr\n");
}

#[tokio::test]
async fn run_refuses_ineligible_before_submitting_op_and_execute_approved_keeps_receipt_safe() {
    let (kernel, env) = setup().await;
    env.add_session("s_child", "room_1", true);
    env.add_session("s_other", "room_1", true);
    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);

    let refused = call_hostexec(
        &kernel,
        "s_child",
        json!({ "action": "run", "machine": "ovh-rise5", "command": "uname" }),
    )
    .await;
    assert!(!refused.ok);
    assert!(env.ops_submitted.lock().unwrap().is_empty());

    kernel
        .call_service(
            SERVICE,
            METHOD_SET_ROOM_ELIGIBILITY,
            Payload::json(&json!({
                "room_id": "room_1",
                "enrollment_id": "mch_1",
                "eligible": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

    let pending = call_hostexec(
        &kernel,
        "s_child",
        json!({
            "action": "run",
            "machine": "ovh-rise5",
            "command": "uname -a",
            "cwd": "/srv/app"
        }),
    )
    .await;
    assert!(!pending.ok);
    assert!(pending.output.contains("op_r1_1"));
    let submitted = env.ops_submitted.lock().unwrap().clone();
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0]["kind"], "machine.exec.mch_1");
    assert_eq!(submitted[0]["class"], "delegated");
    assert_eq!(submitted[0]["card"]["title"], "Run command on ovh-rise5");
    assert_eq!(submitted[0]["card"]["body"], "");
    assert_eq!(submitted[0]["card"]["details"]["target"], "dyna@100.64.0.10:22");
    assert_eq!(submitted[0]["card"]["details"]["command"], "uname -a");
    assert_eq!(submitted[0]["card"]["details"]["cwd"], "/srv/app");
    assert!(submitted[0]["card"]["details"].get("machine").is_none());

    assert_approved_receipt_and_scoped_reads(&kernel, submitted[0]["args"].clone()).await;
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

async fn assert_exec_failure_case(
    kernel: &Kernel,
    env: &FakeEnv,
    op_id: &str,
    res: ExecShellRes,
    expected_status: &str,
) {
    let args = json!({
        "enrollment_id": "mch_1",
        "slug": "ovh-rise5",
        "expected_peer": {
            "destination": "100.64.0.10",
            "port": 22,
            "user": "dyna",
            "host_key": KEY_A
        },
        "command": "exit 7"
    });
    *env.next_exec_res.lock().unwrap() = Some(res);
    let receipt: Value = kernel
        .call_service(
            SERVICE,
            METHOD_EXECUTE_APPROVED,
            Payload::json(&json!({
                "op_id": op_id,
                "kind": "machine.exec.mch_1",
                "room_id": "room_1",
                "actor": { "kind": "session", "session": "s_child" },
                "args": args,
                "requested_by": ID
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["status"], expected_status);
    let text = receipt.to_string();
    assert!(!text.contains("RAW_SECRET_OUT") && !text.contains("RAW_SECRET_ERR"));
    let read = call_hostexec(
        kernel,
        "s_child",
        json!({ "action": "read_output", "op_id": op_id }),
    )
    .await;
    assert!(read.ok, "cached output must remain readable: {read:?}");
    assert!(read.output.contains("RAW_SECRET_OUT"));
}

#[tokio::test]
async fn execute_approved_returns_sanitized_failed_and_interrupted_receipts_without_leaking_output() {
    let (kernel, env) = setup().await;
    env.add_session("s_child", "room_1", true);
    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);
    kernel
        .call_service(
            SERVICE,
            METHOD_SET_ROOM_ELIGIBILITY,
            Payload::json(&json!({
                "room_id": "room_1",
                "enrollment_id": "mch_1",
                "eligible": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();

    for (op_id, status, exit_code, expected_status) in [
        ("op_fail", ExecStatus::Failed, Some(7), "failed"),
        ("op_int", ExecStatus::UnknownInterrupted, None, "unknown_interrupted"),
    ] {
        let res = ExecShellRes {
            ok: false,
            exit_code,
            stdout: "RAW_SECRET_OUT".to_owned(),
            stderr: "RAW_SECRET_ERR".to_owned(),
            truncated: false,
            status,
        };
        assert_exec_failure_case(&kernel, &env, op_id, res, expected_status).await;
    }
    assert!(crate::tool::tool_def().description.contains("never pass secrets"));
}

#[tokio::test]
async fn busy_refusal_reports_refused_status_not_unknown_interrupted() {
    let (kernel, env) = setup().await;
    env.add_session("s_root", "room_1", true);
    env.add_machine("mch_1", "ovh-rise5", MachineState::Active);
    kernel
        .call_service(
            SERVICE,
            METHOD_SET_ROOM_ELIGIBILITY,
            Payload::json(&json!({
                "room_id": "room_1",
                "enrollment_id": "mch_1",
                "eligible": true
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    *env.op_submit_mode.lock().unwrap() = "machine_busy".to_owned();

    let res = call_hostexec(
        &kernel,
        "s_root",
        json!({ "action": "run", "machine": "ovh-rise5", "command": "uname -a" }),
    )
    .await;
    assert!(!res.ok);
    let parsed: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["cause"], "machine_busy");
    assert_eq!(parsed["status"], "refused");
}
