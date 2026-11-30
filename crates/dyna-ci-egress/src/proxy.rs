use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream, lookup_host};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout, timeout_at};

use crate::addr::is_public;
use crate::pacer::{HOST_RATE_BYTES_PER_SEC, HostPacer, JobSlot};

pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
pub const DEFAULT_TUNNELS: usize = 256;
pub const DEFAULT_CLOSE_WAIT: Duration = Duration::from_secs(60);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(30);
const COPY_BUF_SIZE: usize = 32 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub tunnels: usize,
    pub close_wait: Duration,
    pub rate: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            tunnels: DEFAULT_TUNNELS,
            close_wait: DEFAULT_CLOSE_WAIT,
            rate: HOST_RATE_BYTES_PER_SEC,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialError {
    Refused(String),
    Failed(String),
}

pub trait TunnelStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> TunnelStream for T {}

pub type BoxStream = Box<dyn TunnelStream>;
pub type DialFuture = Pin<Box<dyn Future<Output = Result<BoxStream, DialError>> + Send>>;

pub trait Dialer: Send + Sync + 'static {
    fn dial(&self, target: String) -> DialFuture;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PublicDialer;

impl Dialer for PublicDialer {
    fn dial(&self, target: String) -> DialFuture {
        Box::pin(async move {
            let deadline = Instant::now() + DIAL_TIMEOUT;
            let addrs: Vec<_> = timeout_at(deadline, lookup_host(&target))
                .await
                .map_err(|_| DialError::Failed("dns lookup timed out".to_owned()))?
                .map_err(|err| DialError::Failed(err.to_string()))?
                .collect();
            if addrs.is_empty() {
                return Err(DialError::Failed("no addresses resolved".to_owned()));
            }
            for addr in &addrs {
                if !is_public(addr.ip()) {
                    return Err(DialError::Refused(format!(
                        "address {} is not public",
                        addr.ip()
                    )));
                }
            }
            let mut last_err = String::from("dial failed");
            for addr in addrs {
                match timeout_at(deadline, TcpStream::connect(addr)).await {
                    Ok(Ok(stream)) => return Ok(Box::new(stream) as BoxStream),
                    Ok(Err(err)) => last_err = err.to_string(),
                    Err(_) => last_err = "connect timed out".to_owned(),
                }
            }
            Err(DialError::Failed(last_err))
        })
    }
}

pub fn bind_slot_listeners(dir: &Path, slots: usize) -> io::Result<Vec<UnixListener>> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let mut listeners = Vec::with_capacity(slots);
    for slot in 0..slots {
        let slot_dir = dir.join(slot.to_string());
        std::fs::create_dir_all(&slot_dir)?;
        #[cfg(unix)]
        std::fs::set_permissions(&slot_dir, std::fs::Permissions::from_mode(0o755))?;
        let sock_path = slot_dir.join("egress.sock");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        #[cfg(unix)]
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o666))?;
        listeners.push(listener);
    }
    Ok(listeners)
}

pub(crate) trait AcceptListener: Send + 'static {
    fn accept_conn(
        &self,
    ) -> Pin<Box<dyn Future<Output = io::Result<UnixStream>> + Send + '_>>;
}

impl AcceptListener for UnixListener {
    fn accept_conn(
        &self,
    ) -> Pin<Box<dyn Future<Output = io::Result<UnixStream>> + Send + '_>> {
        Box::pin(async move { self.accept().await.map(|(stream, _)| stream) })
    }
}

pub async fn serve(
    listeners: Vec<UnixListener>,
    dialer: Arc<dyn Dialer>,
    limits: Limits,
    shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    serve_any(listeners, dialer, limits, shutdown).await
}

pub(crate) async fn serve_any<L: AcceptListener>(
    listeners: Vec<L>,
    dialer: Arc<dyn Dialer>,
    limits: Limits,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let pacer = HostPacer::new(listeners.len(), limits.rate);
    let (internal_tx, internal_rx) = watch::channel(*shutdown.borrow());
    let mut set = JoinSet::new();
    for (idx, listener) in listeners.into_iter().enumerate() {
        let slot = JobSlot::new(idx, Arc::clone(&pacer), limits.tunnels);
        let dialer = Arc::clone(&dialer);
        let rx = internal_rx.clone();
        set.spawn(accept_loop(listener, dialer, limits.close_wait, slot, rx));
    }
    let mut first_err: Option<io::Error> = None;
    loop {
        tokio::select! {
            changed = shutdown.changed(), if !*internal_tx.borrow() => {
                if changed.is_err() || *shutdown.borrow() {
                    let _ = internal_tx.send(true);
                }
            }
            joined = set.join_next() => {
                let Some(outcome) = joined else {
                    break;
                };
                if let Ok(Err(err)) = outcome && first_err.is_none() {
                    first_err = Some(err);
                    let _ = internal_tx.send(true);
                }
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

async fn accept_loop<L: AcceptListener>(
    listener: L,
    dialer: Arc<dyn Dialer>,
    close_wait: Duration,
    slot: JobSlot,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return Ok(());
                }
            }
            accepted = listener.accept_conn() => {
                match accepted {
                    Ok(mut stream) => {
                        let Some(permit) = slot.try_acquire() else {
                            let _ = write_status(&mut stream, 429, "Too Many Requests").await;
                            continue;
                        };
                        let dialer = Arc::clone(&dialer);
                        let slot = slot.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_conn(stream, dialer, close_wait, slot).await;
                        });
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

enum ParsedRequest {
    Connect { target: String, leftover: Vec<u8> },
    Forbidden,
    Drop,
}

async fn handle_conn(
    mut client: UnixStream,
    dialer: Arc<dyn Dialer>,
    close_wait: Duration,
    slot: JobSlot,
) {
    let (target, leftover) = match read_connect_request(&mut client).await {
        ParsedRequest::Connect { target, leftover } => (target, leftover),
        ParsedRequest::Forbidden => {
            let _ = write_status(&mut client, 403, "Forbidden").await;
            return;
        }
        ParsedRequest::Drop => return,
    };
    let upstream = match dialer.dial(target).await {
        Ok(stream) => stream,
        Err(DialError::Refused(_)) => {
            let _ = write_status(&mut client, 403, "Forbidden").await;
            return;
        }
        Err(DialError::Failed(_)) => {
            let _ = write_status(&mut client, 502, "Bad Gateway").await;
            return;
        }
    };
    if write_status(&mut client, 200, "OK").await.is_err() {
        return;
    }
    tunnel(client, upstream, leftover, close_wait, slot).await;
}

async fn read_connect_request(stream: &mut UnixStream) -> ParsedRequest {
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 2048];
    let header_end = match timeout(REQUEST_TIMEOUT, async {
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_header_end(&buf) {
                return Some(pos);
            }
            if buf.len() >= MAX_REQUEST_BYTES {
                return None;
            }
        }
    })
    .await
    {
        Ok(Some(pos)) if pos <= MAX_REQUEST_BYTES => pos,
        _ => return ParsedRequest::Drop,
    };
    let Ok(header_text) = std::str::from_utf8(&buf[..header_end]) else {
        return ParsedRequest::Drop;
    };
    let Some(first_line) = header_text.split("\r\n").next() else {
        return ParsedRequest::Drop;
    };
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return ParsedRequest::Drop;
    };
    if !version.starts_with("HTTP/") || parts.next().is_some() {
        return ParsedRequest::Drop;
    }
    let valid_port = split_host_port(target).is_some_and(|(_, port)| port == "443");
    if method != "CONNECT" || !valid_port {
        return ParsedRequest::Forbidden;
    }
    let leftover = buf[header_end..].to_vec();
    ParsedRequest::Connect {
        target: target.to_owned(),
        leftover,
    }
}

async fn tunnel(
    client: UnixStream,
    upstream: BoxStream,
    leftover: Vec<u8>,
    close_wait: Duration,
    slot: JobSlot,
) {
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut up_read, mut up_write) = tokio::io::split(upstream);
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let up_slot = slot.clone();
    let client_to_up = tokio::spawn(async move {
        if !leftover.is_empty() {
            up_slot.pace(leftover.len()).await;
            if up_write.write_all(&leftover).await.is_err() {
                let _ = done_tx.send(());
                return;
            }
        }
        let _ = paced_copy(&mut client_read, &mut up_write, &up_slot).await;
        let _ = up_write.shutdown().await;
        let _ = done_tx.send(());
    });
    let _ = copy_upstream_to_client(&mut up_read, &mut client_write, &slot, done_rx, close_wait)
        .await;
    let _ = client_write.shutdown().await;
    let _ = client_to_up.await;
}

async fn paced_copy<R, W>(reader: &mut R, writer: &mut W, slot: &JobSlot) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        slot.pace(n).await;
        writer.write_all(&buf[..n]).await?;
    }
}

async fn copy_upstream_to_client<R, W>(
    reader: &mut R,
    writer: &mut W,
    slot: &JobSlot,
    mut client_done: oneshot::Receiver<()>,
    close_wait: Duration,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut deadline: Option<Instant> = None;
    loop {
        let n = match deadline {
            Some(until) => match timeout_at(until, reader.read(&mut buf)).await {
                Ok(res) => res?,
                Err(_) => return Ok(()),
            },
            None => tokio::select! {
                res = reader.read(&mut buf) => res?,
                _ = &mut client_done => {
                    deadline = Some(Instant::now() + close_wait);
                    continue;
                }
            },
        };
        if n == 0 {
            return Ok(());
        }
        slot.pace(n).await;
        writer.write_all(&buf[..n]).await?;
    }
}

async fn write_status(stream: &mut UnixStream, code: u16, reason: &str) -> io::Result<()> {
    let text = format!("HTTP/1.1 {code} {reason}\r\n\r\n");
    stream.write_all(text.as_bytes()).await?;
    stream.flush().await
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

fn split_host_port(target: &str) -> Option<(&str, &str)> {
    if let Some(rest) = target.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?;
        if host.is_empty() || port.is_empty() {
            return None;
        }
        return Some((host, port));
    }
    let (host, port) = target.rsplit_once(':')?;
    if host.is_empty() || port.is_empty() || host.contains(':') {
        return None;
    }
    Some((host, port))
}
