use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use dyna_ci_core::{BoxFuture, CiError, ScaleCallback, ScalesetClient};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

#[derive(Serialize)]
struct HelperCmd<'a> {
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    req_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    set: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity: Option<usize>,
}

#[derive(Deserialize)]
struct HelperEvent {
    op: String,
    #[serde(default)]
    req_id: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    assigned: usize,
    #[serde(default)]
    runner_id: i64,
    #[serde(default)]
    config: String,
    #[serde(default)]
    error: String,
}

struct ListenerEntry {
    scale: ScaleCallback,
    exited: oneshot::Sender<Result<(), CiError>>,
}

type JitReplyTx = oneshot::Sender<Result<(i64, String), CiError>>;
type DeleteReplyTx = oneshot::Sender<Result<(), CiError>>;

#[derive(Default)]
struct SharedMaps {
    listeners: BTreeMap<String, ListenerEntry>,
    pending_jit: BTreeMap<String, JitReplyTx>,
    pending_del: BTreeMap<String, DeleteReplyTx>,
}

struct RunningHelper {
    stdin_tx: mpsc::UnboundedSender<String>,
    maps: Arc<StdMutex<SharedMaps>>,
    alive: Arc<AtomicBool>,
}

pub(crate) struct HelperScalesetClient {
    binary: String,
    token: RwLock<String>,
    running: Mutex<Option<RunningHelper>>,
    seq: AtomicU64,
}

impl HelperScalesetClient {
    pub(crate) fn new(binary: String) -> Self {
        Self {
            binary,
            token: RwLock::new(String::new()),
            running: Mutex::new(None),
            seq: AtomicU64::new(1),
        }
    }

    pub(crate) async fn set_token(&self, token: String) {
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = token.clone();
        let guard = self.running.lock().await;
        if let Some(ref helper) = *guard {
            let _ = send_cmd(
                &helper.stdin_tx,
                &HelperCmd {
                    op: "init",
                    token: Some(&token),
                    id: None,
                    req_id: None,
                    repo: None,
                    set: None,
                    name: None,
                    capacity: None,
                },
            );
        }
    }

    async fn ensure_running(&self) -> Result<(mpsc::UnboundedSender<String>, Arc<StdMutex<SharedMaps>>), CiError> {
        let token = self.token.read().unwrap_or_else(|e| e.into_inner()).clone();
        if token.is_empty() {
            return Err(CiError::NoGitHubCredential);
        }
        let mut guard = self.running.lock().await;
        if let Some(ref helper) = *guard
            && helper.alive.load(Ordering::SeqCst)
            && !helper.stdin_tx.is_closed()
        {
            return Ok((helper.stdin_tx.clone(), Arc::clone(&helper.maps)));
        }
        let spawned = spawn_helper(&self.binary, &token)?;
        let pair = (spawned.stdin_tx.clone(), Arc::clone(&spawned.maps));
        *guard = Some(spawned);
        Ok(pair)
    }

    fn next_id(&self, prefix: &str) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{n}")
    }
}

fn spawn_helper(binary: &str, token: &str) -> Result<RunningHelper, CiError> {
    let mut child = Command::new(binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| CiError::Other(format!("spawn {binary}: {err}")))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| CiError::Other("helper stdin unavailable".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CiError::Other("helper stdout unavailable".to_owned()))?;
    let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<String>();
    let maps = Arc::new(StdMutex::new(SharedMaps::default()));
    let alive = Arc::new(AtomicBool::new(true));
    send_cmd(
        &stdin_tx,
        &HelperCmd {
            op: "init",
            token: Some(token),
            id: None,
            req_id: None,
            repo: None,
            set: None,
            name: None,
            capacity: None,
        },
    )?;
    run_io_tasks(
        HelperIo {
            child,
            stdin,
            stdout,
            stdin_rx,
            stdin_tx: stdin_tx.clone(),
        },
        Arc::clone(&maps),
        Arc::clone(&alive),
    );
    Ok(RunningHelper {
        stdin_tx,
        maps,
        alive,
    })
}

struct HelperIo {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    stdin_rx: mpsc::UnboundedReceiver<String>,
    stdin_tx: mpsc::UnboundedSender<String>,
}

fn run_io_tasks(
    mut io: HelperIo,
    maps: Arc<StdMutex<SharedMaps>>,
    alive: Arc<AtomicBool>,
) {
    let maps_w = Arc::clone(&maps);
    let alive_w = Arc::clone(&alive);
    tokio::spawn(async move {
        while let Some(line) = io.stdin_rx.recv().await {
            if io.stdin.write_all(line.as_bytes()).await.is_err()
                || io.stdin.write_all(b"\n").await.is_err()
                || io.stdin.flush().await.is_err()
            {
                break;
            }
        }
        alive_w.store(false, Ordering::SeqCst);
        fail_all_pending(&maps_w);
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(io.stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(ev) = serde_json::from_str::<HelperEvent>(&line) {
                handle_event(ev, &maps, &io.stdin_tx);
            }
        }
        let _ = io.child.wait().await;
        alive.store(false, Ordering::SeqCst);
        fail_all_pending(&maps);
    });
}

fn handle_event(
    ev: HelperEvent,
    maps: &Arc<StdMutex<SharedMaps>>,
    stdin_tx: &mpsc::UnboundedSender<String>,
) {
    match ev.op.as_str() {
        "scale_req" => dispatch_scale_req(ev, maps, stdin_tx),
        "listener_exited" => {
            if let Some(entry) = maps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .listeners
                .remove(&ev.id)
            {
                let _ = entry.exited.send(map_helper_err(&ev.error));
            }
        }
        "jit_res" => {
            if let Some(tx) = maps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending_jit
                .remove(&ev.req_id)
            {
                let res = map_helper_err(&ev.error).map(|()| (ev.runner_id, ev.config));
                let _ = tx.send(res);
            }
        }
        "delete_res" => {
            if let Some(tx) = maps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending_del
                .remove(&ev.req_id)
            {
                let _ = tx.send(map_helper_err(&ev.error));
            }
        }
        _ => {}
    }
}

fn dispatch_scale_req(
    ev: HelperEvent,
    maps: &Arc<StdMutex<SharedMaps>>,
    stdin_tx: &mpsc::UnboundedSender<String>,
) {
    let cb = maps
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .listeners
        .get(&ev.id)
        .map(|l| Arc::clone(&l.scale));
    let Some(scale) = cb else {
        return;
    };
    let tx = stdin_tx.clone();
    let req_id = ev.req_id;
    let assigned = ev.assigned;
    tokio::spawn(async move {
        let capacity = scale(assigned).await;
        let _ = send_cmd(
            &tx,
            &HelperCmd {
                op: "scale_reply",
                token: None,
                id: None,
                req_id: Some(&req_id),
                repo: None,
                set: None,
                name: None,
                capacity: Some(capacity),
            },
        );
    });
}

fn fail_all_pending(maps: &Arc<StdMutex<SharedMaps>>) {
    let mut guard = maps.lock().unwrap_or_else(|e| e.into_inner());
    let listeners = std::mem::take(&mut guard.listeners);
    let jits = std::mem::take(&mut guard.pending_jit);
    let dels = std::mem::take(&mut guard.pending_del);
    drop(guard);
    for entry in listeners.into_values() {
        let _ = entry
            .exited
            .send(Err(CiError::Other("scaleset helper exited".to_owned())));
    }
    for tx in jits.into_values() {
        let _ = tx.send(Err(CiError::Other("scaleset helper exited".to_owned())));
    }
    for tx in dels.into_values() {
        let _ = tx.send(Err(CiError::Other("scaleset helper exited".to_owned())));
    }
}

fn map_helper_err(err: &str) -> Result<(), CiError> {
    if err.is_empty() {
        Ok(())
    } else if err == "no GitHub credential" {
        Err(CiError::NoGitHubCredential)
    } else {
        Err(CiError::Other(err.to_owned()))
    }
}

fn send_cmd(tx: &mpsc::UnboundedSender<String>, cmd: &HelperCmd<'_>) -> Result<(), CiError> {
    let line = serde_json::to_string(cmd).map_err(|e| CiError::Other(e.to_string()))?;
    tx.send(line)
        .map_err(|_| CiError::Other("scaleset helper closed".to_owned()))
}

impl ScalesetClient for HelperScalesetClient {
    fn listen<'a>(
        &'a self,
        repo: &'a str,
        set: &'a str,
        mut cancel: watch::Receiver<bool>,
        scale: ScaleCallback,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            if *cancel.borrow() {
                return Ok(());
            }
            let (tx, maps) = self.ensure_running().await?;
            let id = self.next_id("l");
            let (exit_tx, mut exit_rx) = oneshot::channel();
            maps.lock()
                .unwrap_or_else(|e| e.into_inner())
                .listeners
                .insert(
                    id.clone(),
                    ListenerEntry {
                        scale,
                        exited: exit_tx,
                    },
                );
            send_cmd(
                &tx,
                &HelperCmd {
                    op: "listen",
                    token: None,
                    id: Some(&id),
                    req_id: None,
                    repo: Some(repo),
                    set: Some(set),
                    name: None,
                    capacity: None,
                },
            )?;
            tokio::select! {
                res = &mut exit_rx => res.unwrap_or(Err(CiError::Other("listener channel closed".to_owned()))),
                _ = cancel.changed() => {
                    let _ = send_cmd(
                        &tx,
                        &HelperCmd {
                            op: "stop",
                            token: None,
                            id: Some(&id),
                            req_id: None,
                            repo: None,
                            set: None,
                            name: None,
                            capacity: None,
                        },
                    );
                    exit_rx.await.unwrap_or(Ok(()))
                }
            }
        })
    }

    fn jit<'a>(
        &'a self,
        repo: &'a str,
        set: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(i64, String), CiError>> {
        Box::pin(async move {
            let (tx, maps) = self.ensure_running().await?;
            let req_id = self.next_id("j");
            let (res_tx, res_rx) = oneshot::channel();
            maps.lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending_jit
                .insert(req_id.clone(), res_tx);
            send_cmd(
                &tx,
                &HelperCmd {
                    op: "jit",
                    token: None,
                    id: None,
                    req_id: Some(&req_id),
                    repo: Some(repo),
                    set: Some(set),
                    name: Some(name),
                    capacity: None,
                },
            )?;
            res_rx
                .await
                .unwrap_or(Err(CiError::Other("jit channel closed".to_owned())))
        })
    }

    fn delete<'a>(&'a self, repo: &'a str, set: &'a str) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let (tx, maps) = self.ensure_running().await?;
            let req_id = self.next_id("d");
            let (res_tx, res_rx) = oneshot::channel();
            maps.lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending_del
                .insert(req_id.clone(), res_tx);
            send_cmd(
                &tx,
                &HelperCmd {
                    op: "delete",
                    token: None,
                    id: None,
                    req_id: Some(&req_id),
                    repo: Some(repo),
                    set: Some(set),
                    name: None,
                    capacity: None,
                },
            )?;
            res_rx
                .await
                .unwrap_or(Err(CiError::Other("delete channel closed".to_owned())))
        })
    }
}
