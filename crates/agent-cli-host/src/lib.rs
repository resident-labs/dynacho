#![forbid(unsafe_code)]

use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use runtime_process::{
    AgentProcess, ProcessError, ProcessFuture, ProcessGuard, ProcessRuntime, ProcessSpawnSpec,
};
use tokio::io::AsyncRead;
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, watch};

#[cfg(test)]
mod tests;

type ExitOutcome = Result<bool, (io::ErrorKind, String)>;

struct NativeProcessGuard {
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    done_rx: watch::Receiver<Option<ExitOutcome>>,
}

impl NativeProcessGuard {
    fn spawn_waiter(mut child: Child) -> Self {
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = watch::channel::<Option<ExitOutcome>>(None);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                res = child.wait() => res
                    .map(|status| status.success())
                    .map_err(|err| (err.kind(), err.to_string())),
                _ = &mut kill_rx => match child.kill().await {
                    Ok(()) => Ok(false),
                    Err(err) => Err((err.kind(), err.to_string())),
                },
            };
            let _ = done_tx.send(Some(outcome));
        });
        Self {
            kill_tx: Mutex::new(Some(kill_tx)),
            done_rx,
        }
    }
}

impl ProcessGuard for NativeProcessGuard {
    fn kill(&self) -> ProcessFuture<'_, io::Result<()>> {
        Box::pin(async move {
            if let Some(tx) = self
                .kill_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = tx.send(());
            }
            let mut rx = self.done_rx.clone();
            let _ = rx.wait_for(Option::is_some).await;
            match rx.borrow().as_ref() {
                Some(Err((kind, msg))) => Err(io::Error::new(*kind, msg.clone())),
                _ => Ok(()),
            }
        })
    }

    fn wait(&self) -> ProcessFuture<'_, io::Result<bool>> {
        Box::pin(async move {
            let mut rx = self.done_rx.clone();
            let _ = rx.wait_for(Option::is_some).await;
            match rx.borrow().as_ref() {
                Some(Ok(success)) => Ok(*success),
                Some(Err((kind, msg))) => Err(io::Error::new(*kind, msg.clone())),
                None => Err(io::Error::other("process waiter stopped unexpectedly")),
            }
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
            if spec.program.as_os_str().is_empty() {
                return Err(ProcessError::new("invalid_input", "program is required"));
            }
            let mut cmd = Command::new(&spec.program);
            cmd.args(&spec.args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(if spec.capture_stderr {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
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
            let mut child = cmd.spawn().map_err(|err| {
                let code = if err.kind() == io::ErrorKind::ExecutableFileBusy {
                    "process_busy"
                } else {
                    "process_spawn"
                };
                ProcessError::new(code, err.to_string())
            })?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| ProcessError::new("process_spawn", "missing child stdin"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProcessError::new("process_spawn", "missing child stdout"))?;
            let stderr = if spec.capture_stderr {
                let err = child
                    .stderr
                    .take()
                    .ok_or_else(|| ProcessError::new("process_spawn", "missing child stderr"))?;
                Some(Box::new(err) as Box<dyn AsyncRead + Send + Unpin>)
            } else {
                None
            };
            Ok(AgentProcess {
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                stderr,
                guard: Arc::new(NativeProcessGuard::spawn_waiter(child)),
            })
        })
    }
}
