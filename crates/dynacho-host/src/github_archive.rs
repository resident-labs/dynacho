use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use dyna_rooms::ComputeHydrateError;
use futures_util::Stream;
use nacho_runtime_cloudflare::hydrate_repo::MAX_HYDRATE_ARCHIVE_BYTES;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, LOCATION, USER_AGENT};
use reqwest::redirect::Policy;
use tokio::io::AsyncRead;
use tokio_util::io::StreamReader;
use url::Url;

const MAX_REDIRECTS: usize = 5;
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const USER_AGENT_VALUE: &str = "dynacho-host/0.1";
const ACCEPT_VALUE: &str = "application/vnd.github+json";
const API_VERSION_HEADER: &str = "x-github-api-version";
const API_VERSION_VALUE: &str = "2022-11-28";

pub(crate) struct TarballFetchReq<'a> {
    pub(crate) api_base: &'a str,
    pub(crate) owner: &'a str,
    pub(crate) repo: &'a str,
    pub(crate) commit_sha: &'a str,
    pub(crate) auth_scheme: &'a str,
    pub(crate) token: &'a str,
}

type BoxedByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>;

pub(crate) struct BoundedArchiveReader {
    inner: StreamReader<BoxedByteStream, Bytes>,
    exceeded_cap: Arc<AtomicBool>,
}

impl BoundedArchiveReader {
    pub(crate) fn exceeded_cap_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.exceeded_cap)
    }
}

impl AsyncRead for BoundedArchiveReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

struct BoundedStream<S> {
    inner: S,
    max_bytes: usize,
    total_bytes: usize,
    done: bool,
    exceeded_cap: Arc<AtomicBool>,
}

impl<S> Stream for BoundedStream<S>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                this.done = true;
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(_))) => {
                this.done = true;
                Poll::Ready(Some(Err(io::Error::other(
                    "GitHub archive stream interrupted",
                ))))
            }
            Poll::Ready(Some(Ok(chunk))) => {
                this.total_bytes = this.total_bytes.saturating_add(chunk.len());
                if this.total_bytes > this.max_bytes {
                    this.done = true;
                    this.exceeded_cap.store(true, Ordering::Relaxed);
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "GitHub archive exceeds 32 MiB limit",
                    ))));
                }
                Poll::Ready(Some(Ok(chunk)))
            }
        }
    }
}

pub(crate) async fn open_tarball_stream(
    req: &TarballFetchReq<'_>,
) -> Result<BoundedArchiveReader, ComputeHydrateError> {
    let initial_url = build_tarball_url(req)?;
    let allow_loopback_http = initial_url.scheme() == "http" && is_loopback_host(&initial_url);
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|err| ComputeHydrateError::new("github_http", err.to_string()))?;
    let mut current_url = initial_url.clone();
    for hop in 0..=MAX_REDIRECTS {
        let same_origin = is_same_origin(&initial_url, &current_url);
        let resp = send_hop(&client, &current_url, req, same_origin).await?;
        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_REDIRECTS {
                return Err(ComputeHydrateError::new(
                    "github_redirect",
                    "GitHub archive download exceeded maximum redirects",
                ));
            }
            current_url = next_redirect_url(&current_url, &resp, allow_loopback_http)?;
            continue;
        }
        if !status.is_success() {
            return Err(ComputeHydrateError::new(
                "github_http",
                format!("GitHub archive download failed with HTTP {}", status.as_u16()),
            ));
        }
        check_content_length(&resp)?;
        let exceeded_cap = Arc::new(AtomicBool::new(false));
        let bounded = BoundedStream {
            inner: resp.bytes_stream(),
            max_bytes: MAX_HYDRATE_ARCHIVE_BYTES,
            total_bytes: 0,
            done: false,
            exceeded_cap: Arc::clone(&exceeded_cap),
        };
        let boxed: BoxedByteStream = Box::pin(bounded);
        return Ok(BoundedArchiveReader {
            inner: StreamReader::new(boxed),
            exceeded_cap,
        });
    }
    Err(ComputeHydrateError::new(
        "github_redirect",
        "GitHub archive download exceeded maximum redirects",
    ))
}

async fn send_hop(
    client: &reqwest::Client,
    url: &Url,
    req: &TarballFetchReq<'_>,
    include_auth: bool,
) -> Result<reqwest::Response, ComputeHydrateError> {
    let mut builder = client
        .get(url.clone())
        .header(USER_AGENT, USER_AGENT_VALUE);
    if include_auth {
        let scheme = req.auth_scheme.trim();
        let auth_header = if scheme.is_empty() {
            format!("Bearer {}", req.token)
        } else {
            format!("{scheme} {}", req.token)
        };
        builder = builder
            .header(AUTHORIZATION, auth_header)
            .header(ACCEPT, ACCEPT_VALUE)
            .header(API_VERSION_HEADER, API_VERSION_VALUE);
    }
    builder.send().await.map_err(|_| {
        ComputeHydrateError::new("github_http", "GitHub archive HTTP request failed")
    })
}

fn next_redirect_url(
    current: &Url,
    resp: &reqwest::Response,
    allow_loopback_http: bool,
) -> Result<Url, ComputeHydrateError> {
    let location = resp
        .headers()
        .get(LOCATION)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .ok_or_else(|| {
            ComputeHydrateError::new(
                "github_redirect",
                "GitHub archive redirect missing Location header",
            )
        })?;
    let next = current.join(location).map_err(|_| {
        ComputeHydrateError::new("github_redirect", "GitHub archive redirect URL is invalid")
    })?;
    validate_redirect_url(&next, allow_loopback_http)?;
    Ok(next)
}

fn check_content_length(resp: &reqwest::Response) -> Result<(), ComputeHydrateError> {
    let Some(raw) = resp.headers().get(CONTENT_LENGTH) else {
        return Ok(());
    };
    let Ok(text) = raw.to_str() else {
        return Ok(());
    };
    let Ok(len) = text.trim().parse::<u64>() else {
        return Ok(());
    };
    if len > u64::try_from(MAX_HYDRATE_ARCHIVE_BYTES).unwrap_or(u64::MAX) {
        return Err(ComputeHydrateError::new(
            "payload_too_large",
            "GitHub archive exceeds 32 MiB limit",
        ));
    }
    Ok(())
}

fn build_tarball_url(req: &TarballFetchReq<'_>) -> Result<Url, ComputeHydrateError> {
    if !is_lower_hex_oid(req.commit_sha) {
        return Err(ComputeHydrateError::new(
            "invalid_input",
            "commit_sha must be a 40-character lowercase hex OID",
        ));
    }
    let base = req.api_base.trim().trim_end_matches('/');
    let mut url = Url::parse(base).map_err(|_| {
        ComputeHydrateError::new("invalid_github_api_base", "invalid GitHub API base URL")
    })?;
    validate_transport_url(&url)?;
    {
        let mut segments = url.path_segments_mut().map_err(|()| {
            ComputeHydrateError::new("invalid_github_api_base", "GitHub API base cannot be a base")
        })?;
        segments.pop_if_empty();
        segments.push("repos");
        segments.push(req.owner);
        segments.push(req.repo);
        segments.push("tarball");
        segments.push(req.commit_sha);
    }
    Ok(url)
}

fn validate_transport_url(url: &Url) -> Result<(), ComputeHydrateError> {
    validate_redirect_url(url, true)
}

pub(crate) fn validate_redirect_url(
    url: &Url,
    allow_loopback_http: bool,
) -> Result<(), ComputeHydrateError> {
    match url.scheme() {
        "https" => Ok(()),
        "http" if allow_loopback_http && is_loopback_host(url) => Ok(()),
        _ => Err(ComputeHydrateError::new(
            "insecure_redirect",
            "GitHub archive transport requires HTTPS",
        )),
    }
}

fn is_loopback_host(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]" | "::1"))
}

fn is_same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

fn is_lower_hex_oid(raw: &str) -> bool {
    raw.len() == 40
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
