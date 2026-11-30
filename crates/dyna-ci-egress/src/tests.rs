use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf, duplex};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, sleep, timeout};

use crate::addr::is_public;
use crate::proxy::{
    AcceptListener, BoxStream, DialError, DialFuture, Dialer, Limits, PublicDialer,
    bind_slot_listeners, serve, serve_any,
};

const CONNECT_443: &str = "CONNECT github.com:443 HTTP/1.1\r\nHost: github.com:443\r\n\r\n";
const TEST_RATE: f64 = (64 * 1024 * 1024) as f64;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "dyna-ci-egress-test-{}-{label}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

struct FnDialer<F, Fut>(F, std::marker::PhantomData<fn() -> Fut>);

impl<F, Fut> Dialer for FnDialer<F, Fut>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<BoxStream, DialError>> + Send + 'static,
{
    fn dial(&self, target: String) -> DialFuture {
        Box::pin((self.0)(target))
    }
}

fn fn_dialer<F, Fut>(f: F) -> Arc<dyn Dialer>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<BoxStream, DialError>> + Send + 'static,
{
    Arc::new(FnDialer(f, std::marker::PhantomData))
}

struct RunningProxy {
    sockets: Vec<PathBuf>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<io::Result<()>>,
    root: PathBuf,
}

impl RunningProxy {
    async fn start(label: &str, jobs: usize, dialer: Arc<dyn Dialer>, limits: Limits) -> Self {
        let root = temp_dir(label);
        let listeners = bind_slot_listeners(&root, jobs).unwrap();
        let sockets = (0..jobs)
            .map(|i| root.join(i.to_string()).join("egress.sock"))
            .collect();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(serve(listeners, dialer, limits, rx));
        Self {
            sockets,
            shutdown: tx,
            task,
            root,
        }
    }

    async fn connect(&self, slot: usize) -> UnixStream {
        UnixStream::connect(&self.sockets[slot]).await.unwrap()
    }

    async fn stop(self) {
        let _ = self.shutdown.send(true);
        let res = self.task.await.unwrap();
        let _ = std::fs::remove_dir_all(&self.root);
        assert!(res.is_ok(), "proxy exited with error: {res:?}");
    }
}

async fn exchange(
    label: &str,
    dialer: Arc<dyn Dialer>,
    request: &str,
) -> (String, BufReader<UnixStream>, RunningProxy) {
    let proxy = RunningProxy::start(label, 1, dialer, Limits::default()).await;
    let mut stream = proxy.connect(0).await;
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status).await.unwrap();
    (status, reader, proxy)
}

#[test]
fn public_refuses_every_internal_range() {
    let cases = [
        ("140.82.114.4", true),
        ("2606:50c0:8000::153", true),
        ("127.0.0.1", false),
        ("::1", false),
        ("10.0.0.1", false),
        ("172.16.0.1", false),
        ("192.168.2.9", false),
        ("169.254.169.254", false),
        ("100.122.131.34", false),
        ("fd7a:115c:a1e0::1", false),
        ("::ffff:192.168.2.1", false),
        ("::ffff:100.100.100.100", false),
        ("0.0.0.0", false),
        ("224.0.0.1", false),
        ("240.0.0.1", false),
        ("fe80::1", false),
        ("64:ff9b::c0a8:201", false),
        ("2002:c0a8:201::", false),
        ("64:ff9b:1::c0a8:201", false),
        ("2001:0:c0a8:201::", false),
        ("::c0a8:201", false),
        ("fec0::1", false),
    ];
    for (addr, want) in cases {
        let parsed: IpAddr = addr.parse().unwrap();
        assert_eq!(is_public(parsed), want, "is_public({addr})");
    }
}

#[tokio::test]
async fn serve_tunnels_https() {
    let seen_target = Arc::new(Mutex::new(String::new()));
    let target_clone = Arc::clone(&seen_target);
    let dialer = fn_dialer(move |target: String| {
        let target_clone = Arc::clone(&target_clone);
        async move {
            *target_clone.lock().unwrap() = target;
            let (near, mut far) = duplex(1024);
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut far);
                let mut line = String::new();
                if reader.read_line(&mut line).await.is_ok() {
                    let _ = far.write_all(format!("echo {line}").as_bytes()).await;
                }
            });
            Ok(Box::new(near) as BoxStream)
        }
    });
    let (status, mut reader, proxy) = exchange("tunnel", dialer, CONNECT_443).await;
    assert!(status.contains("200"), "{status:?}");
    let mut blank = String::new();
    reader.read_line(&mut blank).await.unwrap();
    reader.get_mut().write_all(b"hello\n").await.unwrap();
    let mut got = String::new();
    reader.read_line(&mut got).await.unwrap();
    assert_eq!(got, "echo hello\n");
    assert_eq!(*seen_target.lock().unwrap(), "github.com:443");
    drop(reader);
    proxy.stop().await;
}

#[tokio::test]
async fn serve_refuses_ports_methods_and_private_addresses() {
    let cases = [
        ("ssh", "CONNECT github.com:22 HTTP/1.1\r\nHost: github.com:22\r\n\r\n"),
        ("http", "GET http://github.com/ HTTP/1.1\r\nHost: github.com\r\n\r\n"),
        ("loopback", "CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n\r\n"),
        ("localhost", "CONNECT localhost:443 HTTP/1.1\r\nHost: localhost:443\r\n\r\n"),
        ("lan", "CONNECT 192.168.2.1:443 HTTP/1.1\r\nHost: 192.168.2.1:443\r\n\r\n"),
        ("tailnet", "CONNECT 100.122.131.34:443 HTTP/1.1\r\nHost: 100.122.131.34:443\r\n\r\n"),
        ("meta", "CONNECT 169.254.169.254:443 HTTP/1.1\r\nHost: 169.254.169.254:443\r\n\r\n"),
    ];
    for (name, request) in cases {
        let (status, reader, proxy) = exchange(name, Arc::new(PublicDialer), request).await;
        assert!(status.contains("403"), "{name}: got {status:?}");
        drop(reader);
        proxy.stop().await;
    }
}

#[tokio::test]
async fn serve_reports_failed_dial() {
    let dialer = fn_dialer(|_| async { Err(DialError::Failed("closed pipe".to_owned())) });
    let (status, reader, proxy) = exchange("badgw", dialer, CONNECT_443).await;
    assert!(status.contains("502"), "{status:?}");
    drop(reader);
    proxy.stop().await;
}

#[tokio::test]
async fn one_job_past_its_tunnels_costs_only_that_job() {
    let hold = Arc::new(Notify::new());
    let (dial_tx, mut dial_rx) = mpsc::channel::<()>(8);
    let hold_clone = Arc::clone(&hold);
    let dialer = fn_dialer(move |_| {
        let hold = Arc::clone(&hold_clone);
        let tx = dial_tx.clone();
        async move {
            let _ = tx.send(()).await;
            hold.notified().await;
            Err(DialError::Failed("done".to_owned()))
        }
    });
    let limits = Limits {
        tunnels: 2,
        close_wait: Duration::from_secs(60),
        rate: (1u64 << 30) as f64,
    };
    let proxy = RunningProxy::start("tunnels", 2, dialer, limits).await;
    let mut held_conns = Vec::new();
    for _ in 0..2 {
        let mut c = proxy.connect(0).await;
        c.write_all(CONNECT_443.as_bytes()).await.unwrap();
        held_conns.push(c);
        timeout(Duration::from_secs(5), dial_rx.recv()).await.unwrap();
    }
    let third = proxy.connect(0).await;
    let mut reader = BufReader::new(third);
    let mut status = String::new();
    timeout(Duration::from_secs(5), reader.read_line(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert!(status.contains("429"), "{status:?}");

    let mut other = proxy.connect(1).await;
    other.write_all(CONNECT_443.as_bytes()).await.unwrap();
    assert!(timeout(Duration::from_secs(5), dial_rx.recv()).await.is_ok());

    hold.notify_waiters();
    drop(held_conns);
    drop(other);
    proxy.stop().await;
}

#[tokio::test]
async fn closed_tunnel_frees_its_slot() {
    let dialer = fn_dialer(|_| async {
        let (near, far) = duplex(64);
        drop(far);
        Ok(Box::new(near) as BoxStream)
    });
    let limits = Limits {
        tunnels: 1,
        close_wait: Duration::from_millis(1),
        rate: (1u64 << 30) as f64,
    };
    let proxy = RunningProxy::start("freeslot", 1, dialer, limits).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    for _ in 0..3 {
        loop {
            assert!(Instant::now() < deadline, "slot was not released");
            let mut conn = proxy.connect(0).await;
            let _ = conn.write_all(CONNECT_443.as_bytes()).await;
            let mut reader = BufReader::new(conn);
            let mut status = String::new();
            let res = reader.read_line(&mut status).await;
            if res.is_ok() && status.contains("429") {
                sleep(Duration::from_millis(5)).await;
                continue;
            }
            assert!(res.is_ok() && status.contains("200"), "{status:?} {res:?}");
            break;
        }
    }
    proxy.stop().await;
}

enum TestListener {
    Real(UnixListener),
    Broken,
}

impl AcceptListener for TestListener {
    fn accept_conn(
        &self,
    ) -> Pin<Box<dyn std::future::Future<Output = io::Result<UnixStream>> + Send + '_>> {
        Box::pin(async move {
            match self {
                Self::Real(l) => l.accept().await.map(|(s, _)| s),
                Self::Broken => Err(io::Error::other("socket broken")),
            }
        })
    }
}

#[tokio::test]
async fn failing_socket_ends_proxy_so_it_restarts() {
    let root = temp_dir("broken");
    let real = UnixListener::bind(root.join("ok.sock")).unwrap();
    let (_tx, rx) = watch::channel(false);
    let dialer = Arc::new(PublicDialer);
    let res = timeout(
        Duration::from_secs(5),
        serve_any(
            vec![TestListener::Real(real), TestListener::Broken],
            dialer,
            Limits::default(),
            rx,
        ),
    )
    .await
    .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(res.is_err());
}

fn flood_dialer() -> Arc<dyn Dialer> {
    fn_dialer(|_| async {
        let (near, mut far) = duplex(64 * 1024);
        tokio::spawn(async move {
            let chunk = vec![0u8; 32 * 1024];
            while far.write_all(&chunk).await.is_ok() {}
        });
        Ok(Box::new(near) as BoxStream)
    })
}

async fn spawn_downloads(
    sock: PathBuf,
    tunnels: usize,
    total: Arc<AtomicI64>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    for _ in 0..tunnels {
        let mut conn = UnixStream::connect(&sock).await.unwrap();
        conn.write_all(CONNECT_443.as_bytes()).await.unwrap();
        let total = Arc::clone(&total);
        handles.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            while let Ok(n) = conn.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                total.fetch_add(n as i64, Ordering::Relaxed);
            }
        }));
    }
    handles
}

#[tokio::test]
async fn jobs_share_rate_evenly_however_many_tunnels_they_hold() {
    let limits = Limits {
        tunnels: 64,
        close_wait: Duration::from_millis(1),
        rate: TEST_RATE,
    };
    let proxy = RunningProxy::start("fair", 2, flood_dialer(), limits).await;
    let hog = Arc::new(AtomicI64::new(0));
    let quiet = Arc::new(AtomicI64::new(0));
    let h1 = spawn_downloads(proxy.sockets[0].clone(), 16, Arc::clone(&hog)).await;
    let h2 = spawn_downloads(proxy.sockets[1].clone(), 1, Arc::clone(&quiet)).await;
    sleep(Duration::from_millis(1200)).await;
    let hog_start = hog.load(Ordering::Relaxed);
    let quiet_start = quiet.load(Ordering::Relaxed);
    sleep(Duration::from_secs(1)).await;
    let got_hog = (hog.load(Ordering::Relaxed) - hog_start) as f64;
    let got_quiet = (quiet.load(Ordering::Relaxed) - quiet_start) as f64;
    for h in h1.into_iter().chain(h2) {
        h.abort();
    }
    proxy.stop().await;
    assert!(got_quiet >= got_hog / 2.0, "hog={got_hog} quiet={got_quiet}");
    assert!(got_hog + got_quiet <= 1.25 * TEST_RATE);
}

#[tokio::test]
async fn idle_job_takes_no_share() {
    let limits = Limits {
        tunnels: 64,
        close_wait: Duration::from_millis(1),
        rate: TEST_RATE,
    };
    let proxy = RunningProxy::start("idle", 3, flood_dialer(), limits).await;
    let mut idle = proxy.connect(1).await;
    idle.write_all(b"CONNECT github.com:443 HTTP/1.1\r\n")
        .await
        .unwrap();
    let busy = Arc::new(AtomicI64::new(0));
    let handles = spawn_downloads(proxy.sockets[0].clone(), 4, Arc::clone(&busy)).await;
    sleep(Duration::from_millis(200)).await;
    let start = busy.load(Ordering::Relaxed);
    sleep(Duration::from_secs(1)).await;
    let got = (busy.load(Ordering::Relaxed) - start) as f64;
    for h in handles {
        h.abort();
    }
    drop(idle);
    proxy.stop().await;
    assert!(got >= TEST_RATE / 2.0, "got={got}");
}

#[tokio::test]
async fn serve_drops_oversized_request() {
    let reached = Arc::new(AtomicU64::new(0));
    let reached_clone = Arc::clone(&reached);
    let dialer = fn_dialer(move |_| {
        reached_clone.fetch_add(1, Ordering::SeqCst);
        async { Err(DialError::Failed("should not dial".to_owned())) }
    });
    let proxy = RunningProxy::start("oversize", 1, dialer, Limits::default()).await;
    let (mut reader, mut writer) = tokio::io::split(proxy.connect(0).await);
    let writer_task = tokio::spawn(async move {
        let _ = writer.write_all(b"CONNECT github.com:443 HTTP/1.1\r\n").await;
        let line = format!("X-Pad: {}\r\n", "a".repeat(1024));
        while writer.write_all(line.as_bytes()).await.is_ok() {}
    });
    let mut sink = Vec::new();
    let res = timeout(Duration::from_secs(5), reader.read_to_end(&mut sink)).await;
    writer_task.abort();
    assert!(res.is_ok(), "proxy did not close oversized request");
    assert_eq!(reached.load(Ordering::SeqCst), 0);
    proxy.stop().await;
}

struct WatchedStream {
    inner: TcpStream,
    closed: Arc<Notify>,
}

impl Drop for WatchedStream {
    fn drop(&mut self) {
        self.closed.notify_waiters();
    }
}

impl AsyncRead for WatchedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for WatchedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn far_end_that_never_closes_cannot_keep_tunnel() {
    let far = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let far_addr = far.local_addr().unwrap();
    let accepted = tokio::spawn(async move { far.accept().await.unwrap().0 });
    let closed = Arc::new(Notify::new());
    let closed_clone = Arc::clone(&closed);
    let dialer = fn_dialer(move |_| {
        let closed = Arc::clone(&closed_clone);
        async move {
            let stream = TcpStream::connect(far_addr)
                .await
                .map_err(|err| DialError::Failed(err.to_string()))?;
            Ok(Box::new(WatchedStream {
                inner: stream,
                closed,
            }) as BoxStream)
        }
    });
    let limits = Limits {
        tunnels: 2,
        close_wait: Duration::from_millis(10),
        rate: TEST_RATE,
    };
    let proxy = RunningProxy::start("closewait", 1, dialer, limits).await;
    let mut conn = proxy.connect(0).await;
    conn.write_all(CONNECT_443.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(conn);
    let mut status = String::new();
    reader.read_line(&mut status).await.unwrap();
    assert!(status.contains("200"), "{status:?}");
    let _held = accepted.await.unwrap();
    reader.get_mut().shutdown().await.unwrap();
    timeout(Duration::from_secs(5), closed.notified())
        .await
        .expect("tunnel outlived its job");
    drop(reader);
    proxy.stop().await;
}

#[tokio::test]
async fn bind_slot_listeners_creates_dirs_and_replaces_stale_sockets() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let root = temp_dir("bind");
    let first = bind_slot_listeners(&root, 2).unwrap();
    let sock0 = root.join("0").join("egress.sock");
    let sock1 = root.join("1").join("egress.sock");
    assert!(sock0.exists());
    assert!(sock1.exists());
    #[cfg(unix)]
    {
        let dir_mode = std::fs::metadata(root.join("0")).unwrap().permissions().mode() & 0o777;
        let sock_mode = std::fs::metadata(&sock0).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o755);
        assert_eq!(sock_mode, 0o666);
    }
    drop(first);
    let second = bind_slot_listeners(&root, 2).unwrap();
    assert_eq!(second.len(), 2);
    drop(second);
    let _ = std::fs::remove_dir_all(&root);
}
