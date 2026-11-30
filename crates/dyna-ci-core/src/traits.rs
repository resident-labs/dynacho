use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use thiserror::Error;
use tokio::sync::watch;
use tokio::time::timeout;

use crate::types::{
    CiRepo, EgressState, HostHealth, HostHeldError, HostInfo, LifecycleBox, PoolNode, Registration,
    Runner, RunnerLayer, RunnerSpec, ServiceRecord,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CiError {
    #[error("no GitHub credential")]
    NoGitHubCredential,

    #[error("host {} is held by {}", .0.host, .0.held.join(", "))]
    HostHeld(HostHeldError),

    #[error("{message}")]
    Build { message: String, log_tail: String },

    #[error("deadline exceeded")]
    Timeout,

    #[error("cancelled")]
    Cancelled,

    #[error("{0}")]
    Other(String),
}

pub trait Clock: Send + Sync {
    fn now_secs(&self) -> i64;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_secs(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    }
}

pub trait CiStore: Send + Sync {
    fn lock_admission<'a>(&'a self) -> BoxFuture<'a, Box<dyn Send + 'a>>;
    fn ci_repos<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CiRepo>, CiError>>;
    fn hosts<'a>(&'a self) -> BoxFuture<'a, Result<Vec<HostInfo>, CiError>>;
    fn lifecycle_boxes<'a>(&'a self) -> BoxFuture<'a, Result<Vec<LifecycleBox>, CiError>>;
    fn pools<'a>(&'a self) -> BoxFuture<'a, Result<Vec<PoolNode>, CiError>>;
    fn services<'a>(&'a self, room: &'a str) -> BoxFuture<'a, Result<Vec<ServiceRecord>, CiError>>;
}

pub trait HostDriver: Send + Sync {
    fn build_runner_image<'a>(
        &'a self,
        layer: Option<&'a RunnerLayer>,
    ) -> BoxFuture<'a, Result<String, CiError>>;

    fn prune_runner_layers<'a>(
        &'a self,
        keep_rooms: Vec<String>,
    ) -> BoxFuture<'a, Result<(), CiError>>;

    fn ensure_egress<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<(), CiError>>;

    fn remove_egress<'a>(&'a self) -> BoxFuture<'a, Result<(), CiError>>;

    fn start_runner<'a>(&'a self, spec: RunnerSpec) -> BoxFuture<'a, Result<(), CiError>>;

    fn list_runners<'a>(
        &'a self,
        reclaim: bool,
        repos: Vec<String>,
    ) -> BoxFuture<'a, Result<(Vec<Runner>, EgressState), CiError>>;

    fn remove_runner<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), CiError>>;
}

pub trait HostProvider: Send + Sync {
    fn driver<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Arc<dyn HostDriver>, CiError>>;
}

pub trait GitHubApi: Send + Sync {
    fn delete_runner<'a>(&'a self, repo: &'a str, id: i64) -> BoxFuture<'a, Result<(), CiError>>;

    fn list_runners<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Registration>, CiError>>;

    fn renew_lease<'a>(
        &'a self,
        repo: &'a str,
        until_secs: i64,
    ) -> BoxFuture<'a, Result<(), CiError>>;
}

pub type ScaleCallback = Arc<dyn Fn(usize) -> BoxFuture<'static, usize> + Send + Sync>;

pub trait ScalesetClient: Send + Sync {
    fn listen<'a>(
        &'a self,
        repo: &'a str,
        set: &'a str,
        cancel: watch::Receiver<bool>,
        scale: ScaleCallback,
    ) -> BoxFuture<'a, Result<(), CiError>>;

    fn jit<'a>(
        &'a self,
        repo: &'a str,
        set: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(i64, String), CiError>>;

    fn delete<'a>(&'a self, repo: &'a str, set: &'a str) -> BoxFuture<'a, Result<(), CiError>>;
}

pub trait LayerProvider: Send + Sync {
    fn layer_id(&self, room: &str) -> Result<String, CiError>;
    fn layer(&self, room: &str) -> Result<Option<RunnerLayer>, CiError>;
}

pub trait HostTelemetry: Send + Sync {
    fn memory_used(&self, _host: &str) -> Option<i64> {
        None
    }
    fn cpu_used(&self, _host: &str) -> Option<f64> {
        None
    }
    fn health(&self, _host: &str) -> Option<HostHealth> {
        None
    }
    fn kick(&self) {}
}

pub trait MessageSession: Send + Sync {
    fn close<'a>(&'a self, deadline: Duration) -> BoxFuture<'a, Result<(), CiError>>;
}

pub async fn close_message_session<S: MessageSession + ?Sized>(session: &S) -> Result<(), CiError> {
    let limit = Duration::from_secs(5);
    match timeout(limit, session.close(limit)).await {
        Ok(res) => res,
        Err(_) => Err(CiError::Timeout),
    }
}

pub trait ScaleSetBackend: Send + Sync {
    fn open_set<'a>(
        &'a self,
        token: &'a str,
        repo: &'a str,
        set: &'a str,
        cancelled: bool,
    ) -> BoxFuture<'a, Result<i64, CiError>>;

    fn delete_set<'a>(&'a self, token: &'a str, set_id: i64) -> BoxFuture<'a, Result<(), CiError>>;
}

pub struct ScalesetAdapter<B: ScaleSetBackend> {
    token: String,
    backend: B,
    sets: Mutex<BTreeMap<(String, String), i64>>,
}

impl<B: ScaleSetBackend> ScalesetAdapter<B> {
    pub fn new(token: impl Into<String>, backend: B) -> Self {
        Self {
            token: token.into(),
            backend,
            sets: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn cached_count(&self) -> usize {
        self.sets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub async fn open(
        &self,
        repo: &str,
        set: &str,
        cancelled: bool,
    ) -> Result<i64, CiError> {
        let key = (repo.to_owned(), set.to_owned());
        if let Some(&id) = self.sets.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Ok(id);
        }
        if self.token.is_empty() {
            return Err(CiError::NoGitHubCredential);
        }
        let id = self.backend.open_set(&self.token, repo, set, cancelled).await?;
        self.sets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, id);
        Ok(id)
    }

    fn forget(&self, repo: &str, set: &str) {
        self.sets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(repo.to_owned(), set.to_owned()));
    }
}

impl<B: ScaleSetBackend + 'static> ScalesetClient for ScalesetAdapter<B> {
    fn listen<'a>(
        &'a self,
        repo: &'a str,
        set: &'a str,
        mut cancel: watch::Receiver<bool>,
        _scale: ScaleCallback,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let canceled = *cancel.borrow();
            let _ = self.open(repo, set, canceled).await?;
            while !*cancel.borrow() {
                if cancel.changed().await.is_err() {
                    break;
                }
            }
            Ok(())
        })
    }

    fn jit<'a>(
        &'a self,
        repo: &'a str,
        set: &'a str,
        _name: &'a str,
    ) -> BoxFuture<'a, Result<(i64, String), CiError>> {
        Box::pin(async move {
            let _ = self.open(repo, set, false).await?;
            Err(CiError::Other("jit not wired in adapter".to_owned()))
        })
    }

    fn delete<'a>(&'a self, repo: &'a str, set: &'a str) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            let id = self.open(repo, set, false).await?;
            self.forget(repo, set);
            self.backend.delete_set(&self.token, id).await
        })
    }
}
