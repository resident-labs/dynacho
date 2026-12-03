#![allow(clippy::unwrap_used)]

mod support;

use dyna_session_contracts::SESSION_TREE;
use dyna_skills::{DynaSkillsNativePlugin, SERVICE};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use support::{MemoryStoragePlugin, call_json};

#[path = "managed_skills/access.rs"]
mod access;
#[path = "managed_skills/probes.rs"]
mod probes;

#[derive(Default)]
struct Spy {
    storage: MemoryStoragePlugin,
    trace: Mutex<Vec<String>>,
    fail_once: Mutex<Option<String>>,
}

impl Spy {
    fn take_trace(&self) -> Vec<String> {
        std::mem::take(&mut *self.trace.lock().unwrap())
    }
}

impl PluginInstance for Spy {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.skills.spy".into(),
            version: "1".into(),
            provides: vec![
                services::STORAGE.into(),
                SESSION_TREE.into(),
                services::TOOLS.into(),
            ],
            requires: vec![],
        }
    }
    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for service in self.describe().provides {
                ctx.provide_service(service)?;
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
            let req: Value = input.parse_json()?;
            match service {
                services::TOOLS => Payload::json(&Value::Null),
                SESSION_TREE => {
                    self.trace
                        .lock()
                        .unwrap()
                        .push(format!("get_node {}", req["session_id"]));
                    let sid = req["session_id"].as_str().unwrap();
                    if sid == "unknown" {
                        return Err(KernelError::plugin("not_found", "no such session"));
                    }
                    Payload::json(
                        &json!({"session_id":if sid=="mismatch" {"someone-else"}else{sid}, "scope_id":if sid=="visitor" {"b"}else{"a"}, "parent_id":(sid=="child").then_some("root"),"active":sid!="closed"}),
                    )
                }
                services::STORAGE => {
                    let key = req.get("key").unwrap_or(&req["prefix"]).as_str().unwrap();
                    let event = format!("{method} {} {key}", req["namespace"].as_str().unwrap());
                    self.trace.lock().unwrap().push(event.clone());
                    if self
                        .fail_once
                        .lock()
                        .unwrap()
                        .take_if(|s| s == &event)
                        .is_some()
                    {
                        return Err(KernelError::plugin(
                            "write_failed",
                            "injected storage failure",
                        ));
                    }
                    self.storage.handle(method, input)
                }
                other => Err(KernelError::ServiceNotFound(other.into())),
            }
        })
    }
}

async fn setup() -> (Kernel, Arc<Spy>) {
    let k = Kernel::new();
    let spy = Arc::new(Spy::default());
    k.register_plugin(spy.clone(), Payload::empty())
        .await
        .unwrap();
    k.register_plugin(
        Arc::new(DynaSkillsNativePlugin::default()),
        Payload::empty(),
    )
    .await
    .unwrap();
    (k, spy)
}

fn save(name: &str, desc: &str, body: &str, root: bool) -> Value {
    let audience = if root { "dyna-audience: root\n" } else { "" };
    json!({"name":name,"skill_md":format!("---\nname: {name}\ndescription: {desc}\n{audience}---\n{body}")})
}

async fn tool(k: &Kernel, sid: &str, args: Value) -> InvokeToolRes {
    call_json(
        k,
        SERVICE,
        "invoke_tool",
        json!({"tool_name":"skill","session_id":sid,"arguments":args}),
    )
    .await
    .unwrap()
}

async fn prompt(k: &Kernel, sid: &str) -> String {
    let req = Payload::json(&json!({"session_id":sid,"base":"", "sections":[]})).unwrap();
    let prompt: Value = k
        .emit("agent.system_prompt", req)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    prompt["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == dyna_skills::ID)
        .and_then(|s| s["content"].as_str())
        .unwrap_or_default()
        .into()
}
