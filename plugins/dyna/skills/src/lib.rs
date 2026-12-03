#![forbid(unsafe_code)]

mod catalog;
mod manifest;
mod pack;
mod store;
mod tool;

use std::sync::Mutex;

use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_contracts::{services, topics};
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::{Value, json};
use tokio::sync::Mutex as WriteGate;

use catalog::Catalog;
pub use manifest::{ID, SERVICE};
use manifest::{PRIORITY, PROVIDES, REQUIRES};
use pack::{SKILL_MD, Save, check_name};
use tool::{Action, Remove};

#[derive(Default)]
pub struct DynaSkillsNativePlugin {
    catalog: Mutex<Option<Catalog>>,
    writes: WriteGate<()>,
}

impl DynaSkillsNativePlugin {
    fn catalog(&self) -> Result<Catalog, KernelError> {
        self.catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.skills is not mounted"))
    }

    async fn save(
        &self,
        catalog: &Catalog,
        namespace: &str,
        input: Save,
    ) -> Result<Value, KernelError> {
        catalog.mutable_name(&input.name)?;
        let (header, pack) = input.validate()?;
        let _guard = self.writes.lock().await;
        store::save(&catalog.ctx, namespace, header, pack).await?;
        Ok(json!({"saved": true}))
    }

    async fn remove(
        &self,
        catalog: &Catalog,
        namespace: &str,
        name: &str,
    ) -> Result<Value, KernelError> {
        check_name(name)?;
        catalog.mutable_name(name)?;
        let _guard = self.writes.lock().await;
        store::remove(&catalog.ctx, namespace, name).await?;
        Ok(json!({"removed": true}))
    }

    async fn invoke(&self, catalog: &Catalog, req: InvokeToolReq) -> Result<Value, KernelError> {
        if req.tool_name != "skill" {
            return Err(KernelError::plugin("unknown_tool", "expected skill"));
        }
        let reader = catalog.reader(&req.session_id).await?;
        let action: Action = serde_json::from_value(req.arguments)
            .map_err(|e| KernelError::plugin("invalid_input", e.to_string()))?;
        match action {
            Action::List {} => Ok(json!(catalog.list(&reader).await?)),
            Action::Read { name, path } => {
                catalog
                    .read(&reader, &name, path.as_deref().unwrap_or(SKILL_MD))
                    .await
            }
            Action::Save(input) if reader.root => {
                self.save(catalog, &reader.namespace, input).await
            }
            Action::Remove { name } if reader.root => {
                self.remove(catalog, &reader.namespace, &name).await
            }
            _ => Err(KernelError::plugin(
                "forbidden",
                "only the room root can save or remove room skills",
            )),
        }
    }
}

impl PluginInstance for DynaSkillsNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let catalog = Catalog::new(ctx.clone())?;
            ctx.provide_service(SERVICE)?;
            ctx.intercept(topics::AGENT_SYSTEM_PROMPT, PRIORITY)?;
            let req = RegisterToolReq {
                plugin_id: ID.into(),
                service: SERVICE.into(),
                def: tool::definition(),
            };
            ctx.call_service(services::TOOLS, "register_tool", Payload::json(&req)?)
                .await?;
            *self.catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some(catalog);
            Ok(())
        })
    }

    fn unmount(&self) -> BoxFuture<'_, Result<(), KernelError>> {
        Box::pin(async move {
            let catalog = self
                .catalog
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(catalog) = catalog {
                catalog
                    .ctx
                    .call_service(
                        services::TOOLS,
                        "unregister_plugin",
                        Payload::json(&json!({"plugin_id":ID}))?,
                    )
                    .await?;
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
            if service != SERVICE {
                return Err(KernelError::ServiceNotFound(service.into()));
            }
            let catalog = self.catalog()?;
            match method {
                "owner_save_global" => Payload::json(
                    &self
                        .save(&catalog, store::GLOBAL, input.parse_json()?)
                        .await?,
                ),
                "owner_remove_global" => {
                    let req: Remove = input.parse_json()?;
                    Payload::json(&self.remove(&catalog, store::GLOBAL, &req.name).await?)
                }
                "invoke_tool" => {
                    let result = self.invoke(&catalog, input.parse_json()?).await;
                    let ok = result.is_ok();
                    Payload::json(&InvokeToolRes {
                        ok,
                        summary: if ok { "skill" } else { "skill failed" }.into(),
                        output: result.map_or_else(|e| e.to_string(), |v| v.to_string()),
                        file_path: None,
                        additions: 0,
                        deletions: 0,
                        backend_used: None,
                        exit_code: None,
                    })
                }
                _ => Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported {SERVICE}.{method}"),
                )),
            }
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != topics::AGENT_SYSTEM_PROMPT {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut prompt: SystemPromptPayload = data.parse_json()?;
            let catalog = self.catalog()?;
            if let Ok(reader) = catalog.reader(&prompt.session_id).await {
                let headers = catalog.list(&reader).await?;
                let lines = headers
                    .into_iter()
                    .map(|h| format!("{}: {}", h.name, h.description))
                    .collect::<Vec<_>>();
                if !lines.is_empty() {
                    prompt.sections.push(SystemPromptSection {
                        id: ID.into(),
                        priority: PRIORITY,
                        content: format!("<dyna_skills>\n{}\n</dyna_skills>", lines.join("\n")),
                    });
                }
            }
            Ok(InterceptOutcome::Pass(Payload::json(&prompt)?))
        })
    }
}

#[cfg(test)]
mod tests;
