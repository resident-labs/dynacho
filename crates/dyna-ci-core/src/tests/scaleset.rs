use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::sleep;

use crate::pool::Pool;
use crate::tests::harness::{Fixture, REPO};
use crate::traits::{
    BoxFuture, CiError, CiStore, Clock, GitHubApi, HostProvider, MessageSession, ScaleCallback,
    ScaleSetBackend, ScalesetAdapter, ScalesetClient, close_message_session,
};

struct StubBackend;

impl ScaleSetBackend for StubBackend {
    fn open_set<'a>(
        &'a self,
        _token: &'a str,
        _repo: &'a str,
        _set: &'a str,
        cancelled: bool,
    ) -> BoxFuture<'a, Result<i64, CiError>> {
        Box::pin(async move {
            if cancelled {
                return Err(CiError::Cancelled);
            }
            Ok(42)
        })
    }

    fn delete_set<'a>(&'a self, _token: &'a str, _set_id: i64) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn sets_without_credential() {
    let s = ScalesetAdapter::new("", StubBackend);
    assert_eq!(
        s.open(REPO, "dyna-small", false).await,
        Err(CiError::NoGitHubCredential)
    );
    let (_tx, rx) = watch::channel(false);
    let cb: ScaleCallback = Arc::new(|_| Box::pin(async { 0 }));
    assert_eq!(
        s.listen(REPO, "dyna-small", rx, cb).await,
        Err(CiError::NoGitHubCredential)
    );
    assert_eq!(
        s.jit(REPO, "dyna-small", "runner").await,
        Err(CiError::NoGitHubCredential)
    );
    assert_eq!(
        s.delete(REPO, "dyna-small").await,
        Err(CiError::NoGitHubCredential)
    );
    assert_eq!(s.cached_count(), 0);
}

#[tokio::test]
async fn sets_nonempty_credential_uses_pat_path() {
    for token in ["not-a-real-token", " "] {
        let s = ScalesetAdapter::new(token, StubBackend);
        assert_eq!(s.open(REPO, "dyna-small", true).await, Err(CiError::Cancelled));
    }
}

#[tokio::test]
async fn pool_without_credential_stops_only_pool() {
    let f = Fixture::new(0);
    f.store.data.lock().unwrap().hosts.clear();
    let sets = Arc::new(ScalesetAdapter::new("", StubBackend));
    let pool = Arc::new(Pool::new(
        Arc::clone(&f.store) as Arc<dyn CiStore>,
        Arc::clone(&f.hosts) as Arc<dyn HostProvider>,
        Arc::clone(&f.api) as Arc<dyn GitHubApi>,
        Arc::clone(&sets) as Arc<dyn ScalesetClient>,
        Arc::clone(&f.clock) as Arc<dyn Clock>,
    ));
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (tick_tx, tick_rx) = mpsc::channel(4);
    let handle = tokio::spawn({
        let p = Arc::clone(&pool);
        async move { p.run(cancel_rx, tick_rx).await }
    });
    sleep(Duration::from_millis(20)).await;
    let _ = tick_tx.send(()).await;
    let stopped_no_cred = handle.await.unwrap();
    assert!(stopped_no_cred);
    assert!(!*cancel_tx.borrow());
    let (runners, waiting) = pool.runners();
    assert_eq!(sets.cached_count(), 0);
    assert!(f.api.data.lock().unwrap().leases.is_empty());
    assert!(runners.is_empty());
    assert!(waiting.is_empty());
}

struct ClosingSession {
    called: Arc<AtomicBool>,
    seen_deadline: Arc<std::sync::Mutex<Option<Duration>>>,
}

impl MessageSession for ClosingSession {
    fn close<'a>(&'a self, deadline: Duration) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.called.store(true, Ordering::SeqCst);
            *self.seen_deadline.lock().unwrap() = Some(deadline);
            Ok(())
        })
    }
}

#[tokio::test]
async fn message_session_close_after_cancellation() {
    let called = Arc::new(AtomicBool::new(false));
    let seen_deadline = Arc::new(std::sync::Mutex::new(None));
    let session = ClosingSession {
        called: Arc::clone(&called),
        seen_deadline: Arc::clone(&seen_deadline),
    };
    close_message_session(&session).await.unwrap();
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(*seen_deadline.lock().unwrap(), Some(Duration::from_secs(5)));
}
