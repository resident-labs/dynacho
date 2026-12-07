use std::path::Path;
use std::sync::Arc;

use nacho_contracts::llm::ImageAttachment;
use runtime_process::{ProcessRuntime, ProcessSpawnSpec};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acp::{AcpClient, PromptInput};
use crate::claude::config::extract_session_id_from_args;
use crate::claude::stream::ClaudeStreamClient;
use crate::host::{HostError, HostFuture};
use crate::vendor::{VendorLaunchSpec, VendorTransport};

pub enum SessionClient {
    Acp(AcpClient),
    Claude(ClaudeStreamClient),
}

impl SessionClient {
    pub async fn spawn_via_runtime(
        runtime: Arc<dyn ProcessRuntime>,
        transport: VendorTransport,
        spec: &VendorLaunchSpec,
        cwd: &Path,
        (allowed_mcp_servers, direct_tool): (Vec<String>, Option<&str>),
    ) -> Result<Self, HostError> {
        let proc = runtime
            .spawn(ProcessSpawnSpec {
                program: spec.program.clone().into(),
                args: spec.args.clone(),
                env: spec.env.clone(),
                env_remove: Vec::new(),
                clear_env: spec.clear_env,
                cwd: Some(cwd.to_path_buf()),
                capture_stderr: false,
            })
            .await
            .map_err(|err| HostError::new(err.code, err.message))?;
        match transport {
            VendorTransport::Acp => Ok(Self::Acp(AcpClient::from_stream(
                proc.stdout,
                proc.stdin,
                Some(proc.guard),
                allowed_mcp_servers,
            ))),
            VendorTransport::ClaudeStream => {
                let session_id = extract_session_id_from_args(&spec.args)
                    .unwrap_or_else(|| "claude_session".to_owned());
                Ok(Self::Claude(ClaudeStreamClient::from_stream(
                    proc.stdout,
                    proc.stdin,
                    session_id,
                    Some(proc.guard),
                    (allowed_mcp_servers, direct_tool.map(str::to_owned)),
                )))
            }
        }
    }

    pub async fn initialize(&self) -> Result<Value, HostError> {
        match self {
            Self::Acp(c) => c.initialize().await,
            Self::Claude(c) => c.initialize().await,
        }
    }

    pub fn negotiated_protocol_version(&self) -> u64 {
        match self {
            Self::Acp(c) => c.negotiated_protocol_version(),
            Self::Claude(_) => 1,
        }
    }

    pub async fn session_set_model(&self, session_id: &str, model: &str) -> Result<Value, HostError> {
        match self {
            Self::Acp(c) => {
                c.session_set_config_option(session_id, "model", json!(model))
                    .await
            }
            Self::Claude(c) => c.set_model(model).await,
        }
    }

    pub(crate) async fn submit_prompt(
        &self,
        session_id: &str,
        input: PromptInput<'_>,
        updates: mpsc::UnboundedSender<Value>,
    ) -> Result<HostFuture<'_, Result<Value, HostError>>, HostError> {
        match self {
            Self::Acp(c) => c.submit_prompt(session_id, input, updates).await,
            Self::Claude(c) => c.submit_prompt(input, updates).await,
        }
    }

    pub async fn session_steer(
        &self,
        session_id: &str,
        prompt: &str,
        images: &[ImageAttachment],
    ) -> Result<Value, HostError> {
        match self {
            Self::Acp(c) => c.session_steer(session_id, prompt, images).await,
            Self::Claude(c) => c.steer(prompt, images).await,
        }
    }

    pub async fn session_cancel(&self, session_id: &str) -> Result<(), HostError> {
        match self {
            Self::Acp(c) => c.session_cancel(session_id).await,
            Self::Claude(c) => c.cancel().await,
        }
    }

    pub async fn kill(&self) -> Result<(), HostError> {
        match self {
            Self::Acp(c) => c.kill().await,
            Self::Claude(c) => c.kill().await,
        }
        .map_err(|err| HostError::new("cli_stop_failed", err.to_string()))
    }
}
