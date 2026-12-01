use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use url::Url;

use crate::files::ConnectFiles;
use crate::host::{Host, HostFuture};
use crate::models::{LinkAttemptState, RelayRoute, ReportedEndpoint};
use crate::relay::RelayClient;
use crate::store;

const MAX_RELAY_ROUTES: usize = 8;
const BACKOFF_MAX_MS: u64 = 60_000;
const HEALTHY_RUN_SECS: i64 = 30;

pub trait TunnelRunner: Send + Sync {
    fn find_binary(&self) -> Option<PathBuf>;

    fn run<'a>(
        &'a self,
        binary: PathBuf,
        token_file: PathBuf,
        shutdown: watch::Receiver<bool>,
    ) -> HostFuture<'a, Result<(), String>>;
}

#[derive(Debug, Default)]
pub struct CloudflaredRunner;

impl TunnelRunner for CloudflaredRunner {
    fn find_binary(&self) -> Option<PathBuf> {
        let path_var = env::var_os("PATH")?;
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("cloudflared");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    fn run<'a>(
        &'a self,
        binary: PathBuf,
        token_file: PathBuf,
        mut shutdown: watch::Receiver<bool>,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let mut child = Command::new(binary)
                .args(["tunnel", "--no-autoupdate", "run", "--token-file"])
                .arg(token_file)
                .kill_on_drop(true)
                .spawn()
                .map_err(|err| err.to_string())?;
            tokio::select! {
                status = child.wait() => {
                    let exit = status.map_err(|err| err.to_string())?;
                    if exit.success() {
                        Ok(())
                    } else {
                        Err(format!("cloudflared exited with {exit}"))
                    }
                }
                _ = shutdown.changed() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    Ok(())
                }
            }
        })
    }
}

pub struct TunnelContext {
    pub files: Arc<ConnectFiles>,
    pub host: Arc<dyn Host>,
    pub runner: Arc<dyn TunnelRunner>,
    pub app_port: u16,
    pub enabled: bool,
    pub routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    pub backoff_base_ms: u64,
}

pub struct TunnelSupervisor {
    wake_tx: mpsc::Sender<()>,
    shutdown_tx: watch::Sender<bool>,
    connector_missing: Arc<AtomicBool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl TunnelSupervisor {
    pub fn start(ctx: TunnelContext) -> Self {
        let (wake_tx, wake_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let connector_missing = Arc::new(AtomicBool::new(false));
        let missing_flag = Arc::clone(&connector_missing);
        let handle = tokio::spawn(run_loop(ctx, missing_flag, wake_rx, shutdown_rx));
        Self {
            wake_tx,
            shutdown_tx,
            connector_missing,
            task: Mutex::new(Some(handle)),
        }
    }

    pub fn wake(&self) {
        let _ = self.wake_tx.try_send(());
    }

    pub fn connector_missing(&self) -> bool {
        self.connector_missing.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self
            .task
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

impl Drop for TunnelSupervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn filter_relay_routes(endpoints: &[ReportedEndpoint]) -> Vec<RelayRoute> {
    let mut out = Vec::new();
    for endpoint in endpoints {
        if out.len() >= MAX_RELAY_ROUTES {
            break;
        }
        let trimmed = endpoint.http_base_url.trim_end_matches('/');
        if !is_relay_reportable_origin(trimmed) {
            continue;
        }
        let kind = match endpoint.kind.as_str() {
            "tailnet" => "tailscale",
            "loopback" => "loopback",
            "relay" => "tunnel",
            _ => "custom",
        };
        out.push(RelayRoute {
            kind: kind.to_owned(),
            app: trimmed.to_owned(),
        });
    }
    out
}

fn is_relay_reportable_origin(origin: &str) -> bool {
    let Ok(parsed) = Url::parse(origin) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (!parsed.path().is_empty() && parsed.path() != "/")
    {
        return false;
    }
    let loopback = host == "127.0.0.1" || host == "localhost" || host == "[::1]";
    parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback)
}

async fn run_loop(
    ctx: TunnelContext,
    missing_flag: Arc<AtomicBool>,
    mut wake_rx: mpsc::Receiver<()>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let base_ms = ctx.backoff_base_ms.max(10);
    let mut backoff_ms = base_ms;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        match step_once(&ctx, &missing_flag, &shutdown_rx).await {
            StepResult::Idle => {
                backoff_ms = base_ms;
                if wait_for_wake(&mut wake_rx, &mut shutdown_rx).await {
                    break;
                }
            }
            StepResult::Exited { healthy } => {
                backoff_ms = if healthy {
                    base_ms
                } else {
                    (backoff_ms.saturating_mul(2)).min(BACKOFF_MAX_MS)
                };
                if wait_backoff(backoff_ms, &mut wake_rx, &mut shutdown_rx).await {
                    break;
                }
            }
        }
    }
}

enum StepResult {
    Idle,
    Exited { healthy: bool },
}

async fn step_once(
    ctx: &TunnelContext,
    missing_flag: &AtomicBool,
    shutdown_rx: &watch::Receiver<bool>,
) -> StepResult {
    if !should_run(ctx).await {
        missing_flag.store(false, Ordering::Relaxed);
        return StepResult::Idle;
    }
    let Some(binary) = ctx.runner.find_binary() else {
        missing_flag.store(true, Ordering::Relaxed);
        return StepResult::Exited { healthy: false };
    };
    missing_flag.store(false, Ordering::Relaxed);
    let Ok(token_file) = prepare_tunnel(ctx).await else {
        return StepResult::Exited { healthy: false };
    };
    let started = ctx.host.now_secs();
    let _ = ctx
        .runner
        .run(binary, token_file, shutdown_rx.clone())
        .await;
    let elapsed = ctx.host.now_secs().saturating_sub(started);
    StepResult::Exited {
        healthy: elapsed >= HEALTHY_RUN_SECS,
    }
}

async fn should_run(ctx: &TunnelContext) -> bool {
    if !ctx.enabled || ctx.app_port == 0 {
        return false;
    }
    let Ok(Some(link)) = store::get_link(ctx.host.as_ref()).await else {
        return false;
    };
    if !link.linked {
        return false;
    }
    let Ok(attempt) = store::get_attempt(ctx.host.as_ref()).await else {
        return false;
    };
    attempt.state != LinkAttemptState::Unlinking
}

async fn prepare_tunnel(ctx: &TunnelContext) -> Result<PathBuf, String> {
    let link = store::get_link(ctx.host.as_ref())
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "not linked".to_owned())?;
    let key = ctx
        .files
        .load_existing_key()
        .map_err(|err| err.to_string())?;
    let relay = RelayClient::new(&link.relay, key).map_err(|err| err.to_string())?;
    let now = ctx.host.now_secs();
    relay
        .report_origin(&link.machine, ctx.app_port, now)
        .await
        .map_err(|err| err.to_string())?;
    let endpoints = ctx
        .routes
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    let relay_routes = filter_relay_routes(&endpoints);
    relay
        .report_routes(&link.machine, &relay_routes, now)
        .await
        .map_err(|err| err.to_string())?;
    if !ctx.files.has_tunnel_token() {
        let token = relay
            .tunnel_token(&link.machine, now)
            .await
            .map_err(|err| err.to_string())?;
        ctx.files
            .save_tunnel_token(&token)
            .map_err(|err| err.to_string())?;
    }
    Ok(ctx.files.tunnel_token_path())
}

async fn wait_for_wake(
    wake_rx: &mut mpsc::Receiver<()>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        msg = wake_rx.recv() => msg.is_none(),
        _ = shutdown_rx.changed() => true,
    }
}

async fn wait_backoff(
    delay_ms: u64,
    wake_rx: &mut mpsc::Receiver<()>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => false,
        msg = wake_rx.recv() => msg.is_none(),
        _ = shutdown_rx.changed() => true,
    }
}
