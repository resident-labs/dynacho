use std::sync::Mutex;

use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http_client;

const ID: &str = "dyna.rooms-client";
const VERSION: &str = "0.1.0";
const SERVICE: &str = "service.dyna_rooms_client";
const TOPIC_AGENT_PRE_MODEL: &str = "agent.pre_model";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: String,
}

impl ClientConfig {
    fn resolve(config: Payload) -> Self {
        let mut parsed: Self = if config.body.is_empty() {
            Self::default()
        } else {
            config.parse_json().unwrap_or_default()
        };
        if parsed.url.is_empty() {
            parsed.url = std::env::var("DYNA_ROOMS_URL").unwrap_or_default();
        }
        if parsed.token.is_empty() {
            parsed.token = std::env::var("DYNA_ROOMS_TOKEN").unwrap_or_default();
        }
        parsed
    }

    fn is_configured(&self) -> bool {
        !self.url.is_empty() && !self.token.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
struct BridgeSteerItem {
    prompt: String,
    #[serde(default)]
    images: Vec<Value>,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct BridgePreModelRes {
    #[serde(default)]
    extra_system: Vec<String>,
    #[serde(default)]
    steers: Vec<BridgeSteerItem>,
}

struct MountedClient {
    ctx: Context,
    config: ClientConfig,
}

pub struct DynaRoomsClientPlugin {
    mounted: Mutex<Option<MountedClient>>,
}

impl DynaRoomsClientPlugin {
    pub fn new() -> Self {
        Self {
            mounted: Mutex::new(None),
        }
    }

    fn mounted_pair(&self) -> Result<(Context, ClientConfig), KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (m.ctx.clone(), m.config.clone()))
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.rooms-client is not mounted"))
    }
}

impl Default for DynaRoomsClientPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginInstance for DynaRoomsClientPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let resolved = ClientConfig::resolve(config);
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.intercept(TOPIC_AGENT_PRE_MODEL, 0)?;
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(MountedClient {
                ctx: ctx.clone(),
                config: resolved,
            });
            register_tools(&ctx).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let prev = self
                .mounted
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take();
            if let Some(mounted) = prev {
                if let Ok(payload) = Payload::json(&json!({ "plugin_id": ID })) {
                    let _ = mounted
                        .ctx
                        .call_service(services::TOOLS, "unregister_plugin", payload)
                        .await;
                }
            }
            Ok(())
        })
    }

    fn invoke_service_from<'a>(
        &'a self,
        _caller: Option<&'a str>,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != SERVICE || method != "invoke_tool" {
                return Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported call {service}.{method}"),
                ));
            }
            let (_, cfg) = self.mounted_pair()?;
            if !cfg.is_configured() {
                return Err(KernelError::plugin(
                    "not_configured",
                    "DYNA_ROOMS_URL and DYNA_ROOMS_TOKEN are required",
                ));
            }
            let req: InvokeToolReq = input.parse_json()?;
            let body = json!({
                "tool_name": req.tool_name,
                "arguments": req.arguments
            });
            let res = http_client::post_json(&cfg.url, "/bridge/tool", &cfg.token, &body)
                .await
                .map_err(|err| KernelError::plugin("bridge_error", err))?;
            if res.status != 200 {
                let err_res = InvokeToolRes {
                    ok: false,
                    summary: format!("bridge error ({})", res.status),
                    output: res.body.to_string(),
                    file_path: None,
                    additions: 0,
                    deletions: 0,
                    backend_used: None,
                    exit_code: None,
                };
                return Payload::json(&err_res);
            }
            Payload::json(&res.body)
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_AGENT_PRE_MODEL {
                return Ok(InterceptOutcome::Pass(data));
            }
            let Ok((ctx, cfg)) = self.mounted_pair() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            if !cfg.is_configured() {
                return Ok(InterceptOutcome::Pass(data));
            }
            let Ok(mut body) = data.parse_json::<Value>() else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let res = match http_client::post_json(&cfg.url, "/bridge/pre_model", &cfg.token, &body).await {
                Ok(res) if res.status == 200 => res,
                _ => return Ok(InterceptOutcome::Pass(data)),
            };
            let Ok(bridge_res) = serde_json::from_value::<BridgePreModelRes>(res.body) else {
                return Ok(InterceptOutcome::Pass(data));
            };
            let session_id = body
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            for steer in bridge_res.steers {
                enqueue_local_steer(&ctx, &session_id, steer).await;
            }
            if let Value::Object(map) = &mut body {
                map.insert("extra_system".to_owned(), json!(bridge_res.extra_system));
            }
            Ok(InterceptOutcome::Pass(Payload::json(&body)?))
        })
    }
}

async fn enqueue_local_steer(ctx: &Context, session_id: &str, steer: BridgeSteerItem) {
    let req = json!({
        "session_id": session_id,
        "prompt": steer.prompt,
        "images": steer.images,
        "id": steer.id
    });
    if let Ok(payload) = Payload::json(&req) {
        let _ = ctx.call_service(services::LOOP, "steer", payload).await;
    }
}

async fn register_tools(ctx: &Context) {
    for def in tool_defs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def,
        };
        if let Ok(payload) = Payload::json(&req) {
            let _ = ctx
                .call_service(services::TOOLS, "register_tool", payload)
                .await;
        }
    }
}

fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "post".to_owned(),
            description: "Post a message to the room feed or mention sessions (@name, @parent, @children, @siblings, @root).".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "mentions": { "type": "array", "items": { "type": "string" } },
                    "reply_to": { "type": "string" },
                    "end_turn": { "type": "boolean" }
                },
                "required": ["text"]
            }),
        },
        ToolDef {
            name: "session".to_owned(),
            description: "Manage sessions in the room tree: start, close, move, or list.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "close", "move", "list"] },
                    "name": { "type": "string" },
                    "parent": { "type": "string" },
                    "session": { "type": "string" },
                    "new_parent": { "type": "string" },
                    "goal": { "type": "string" },
                    "done_when": { "type": "string" },
                    "brief": { "type": "string" },
                    "profile": { "type": "string" },
                    "host": { "type": "string" }
                },
                "required": ["action"]
            }),
        },
    ]
}
