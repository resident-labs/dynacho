#![forbid(unsafe_code)]

use std::io;
use std::process::Stdio;
use std::sync::Arc;

use runtime_process::{
    AgentProcess, ProcessError, ProcessFuture, ProcessGuard, ProcessRuntime, ProcessSpawnSpec,
};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[cfg(test)]
mod tests;

struct NativeProcessGuard {
    child: Mutex<Option<Child>>,
}

impl ProcessGuard for NativeProcessGuard {
    fn kill(&self) -> ProcessFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let mut guard = self.child.lock().await;
            if let Some(child) = guard.as_mut() {
                child.kill().await?;
                *guard = None;
            }
            Ok(())
        })
    }
}

#[derive(Default)]
pub struct AgentCliHost;

impl AgentCliHost {
    pub fn new() -> Self {
        Self
    }
}

impl ProcessRuntime for AgentCliHost {
    fn spawn(&self, spec: ProcessSpawnSpec) -> ProcessFuture<'_, Result<AgentProcess, ProcessError>> {
        Box::pin(async move {
            let program = spec.program.trim();
            if program.is_empty() {
                return Err(ProcessError::new("invalid_input", "program is required"));
            }
            let mut cmd = Command::new(program);
            cmd.args(&spec.args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if let Some(cwd) = &spec.cwd {
                cmd.current_dir(cwd);
            }
            if spec.clear_env {
                cmd.env_clear();
            }
            for (key, value) in &spec.env {
                cmd.env(key, value);
            }
            let mut child = cmd
                .spawn()
                .map_err(|err| ProcessError::new("process_spawn", err.to_string()))?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| ProcessError::new("process_spawn", "missing child stdin"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProcessError::new("process_spawn", "missing child stdout"))?;
            Ok(AgentProcess {
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                guard: Arc::new(NativeProcessGuard {
                    child: Mutex::new(Some(child)),
                }),
            })
        })
    }
}
