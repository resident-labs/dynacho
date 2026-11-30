use std::fmt;
use std::time::Duration;

use futures_util::StreamExt;
use nacho_kernel::BoxFuture;
use thiserror::Error;
use wreq::header::{HeaderMap, HeaderName, HeaderValue, OrigHeaderMap};
use wreq::redirect::Policy;
use wreq::tls::{AlpnProtocol, KeyShare, TlsOptions, TlsVersion};
use wreq::{Client, Method};

use crate::vendor::VendorError;
use crate::vendor::codex::{
    CodexHttpMethod, CodexHttpRequest, CodexHttpResponse, CodexTransport,
};

pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(600);
pub const DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
pub const USAGE_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

pub const CLAUDE_TLS_CURVES: &str = "X25519:P-256:P-384";
pub const CLAUDE_TLS_SIGALGS: &str = "ecdsa_secp256r1_sha256:rsa_pss_rsae_sha256:rsa_pkcs1_sha256:ecdsa_secp384r1_sha384:rsa_pss_rsae_sha384:rsa_pkcs1_sha384:rsa_pss_rsae_sha512:rsa_pkcs1_sha512:rsa_pkcs1_sha1";
pub const CLAUDE_TLS_CIPHERS: &str = "TLS_AES_128_GCM_SHA256:TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:ECDHE-ECDSA-AES128-SHA:ECDHE-RSA-AES128-SHA:ECDHE-ECDSA-AES256-SHA:ECDHE-RSA-AES256-SHA:AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectMode {
    Default,
    None,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct OrderedHeaders {
    entries: Vec<(String, String)>,
}

impl OrderedHeaders {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn push(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.entries.push((name.into(), value.into()));
    }

    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    pub fn get_ci(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn to_wreq_headers(&self) -> Result<(HeaderMap, OrigHeaderMap), HttpClientError> {
        let mut headers = HeaderMap::with_capacity(self.entries.len());
        let mut orig = OrigHeaderMap::with_capacity(self.entries.len());
        for (name, value) in &self.entries {
            orig.insert(name.clone());
            if name.eq_ignore_ascii_case("accept-encoding")
                && value.eq_ignore_ascii_case("gzip, deflate, br, zstd")
            {
                continue;
            }
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| HttpClientError::InvalidHeader(name.clone()))?;
            let header_value = HeaderValue::from_str(value)
                .map_err(|_| HttpClientError::InvalidHeader(name.clone()))?;
            headers.append(header_name, header_value);
        }
        Ok((headers, orig))
    }
}

impl fmt::Debug for OrderedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        for (name, value) in &self.entries {
            if is_secret_header(name) {
                list.entry(&(name.as_str(), "[REDACTED]"));
            } else {
                list.entry(&(name.as_str(), value.as_str()));
            }
        }
        list.finish()
    }
}

fn is_secret_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("set-cookie")
}

#[derive(Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: OrderedHeaders,
    pub body: Vec<u8>,
    pub redirect: RedirectMode,
    pub max_body_bytes: usize,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &self.headers)
            .field("body_len", &self.body.len())
            .field("redirect", &self.redirect)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

#[derive(Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if is_secret_header(k) {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &redacted)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl HttpResponse {
    pub fn header_ci(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        if let Some(raw) = self.header_ci("retry-after")
            && let Ok(secs) = raw.trim().parse::<u64>()
        {
            return Some(secs);
        }
        if let Some(raw) = self.header_ci("retry-after-ms")
            && let Ok(ms) = raw.trim().parse::<u64>()
        {
            return Some(ms.div_ceil(1000));
        }
        None
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HttpClientError {
    #[error("failed to build http client: {0}")]
    Build(String),

    #[error("invalid header '{0}'")]
    InvalidHeader(String),

    #[error("http transport error: {0}")]
    Transport(String),

    #[error("response body exceeds limit of {0} bytes")]
    BodyTooLarge(usize),
}

pub trait HttpTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpClientError>>;
}

pub struct PoolHttpClient {
    standard: Client,
    no_redirect: Client,
}

impl PoolHttpClient {
    pub fn new(timeout: Duration) -> Result<Self, HttpClientError> {
        let standard = build_wreq_client(timeout, RedirectMode::Default)?;
        let no_redirect = build_wreq_client(timeout, RedirectMode::None)?;
        Ok(Self {
            standard,
            no_redirect,
        })
    }

    pub fn claude_default() -> Result<Self, HttpClientError> {
        Self::new(DEFAULT_HTTP_TIMEOUT)
    }

    async fn execute(&self, req: HttpRequest) -> Result<HttpResponse, HttpClientError> {
        let client = match req.redirect {
            RedirectMode::Default => &self.standard,
            RedirectMode::None => &self.no_redirect,
        };
        let method = match req.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
        };
        let (headers, orig_headers) = req.headers.to_wreq_headers()?;
        let mut builder = client
            .request(method, &req.url)
            .headers(headers)
            .orig_headers(orig_headers);
        if !req.body.is_empty() {
            builder = builder.body(req.body);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| HttpClientError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let headers = extract_response_headers(resp.headers());
        let body = read_bounded_body(resp, req.max_body_bytes).await?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

impl HttpTransport for PoolHttpClient {
    fn send<'a>(
        &'a self,
        req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpClientError>> {
        Box::pin(self.execute(req))
    }
}

impl CodexTransport for PoolHttpClient {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>> {
        Box::pin(async move {
            let mut headers = OrderedHeaders::new();
            for (name, value) in req.headers {
                headers.push(name, value);
            }
            let http_req = HttpRequest {
                method: match req.method {
                    CodexHttpMethod::Get => HttpMethod::Get,
                    CodexHttpMethod::Post => HttpMethod::Post,
                },
                url: req.url,
                headers,
                body: req.body,
                redirect: if req.allow_redirects {
                    RedirectMode::Default
                } else {
                    RedirectMode::None
                },
                max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            };
            let resp = self
                .execute(http_req)
                .await
                .map_err(|e| VendorError::Network(e.to_string()))?;
            Ok(CodexHttpResponse {
                status: resp.status,
                headers: resp.headers,
                body: resp.body,
            })
        })
    }
}

pub fn claude_tls_options() -> TlsOptions {
    TlsOptions::builder()
        .alpn_protocols([AlpnProtocol::HTTP1])
        .min_tls_version(TlsVersion::TLS_1_2)
        .max_tls_version(TlsVersion::TLS_1_3)
        .session_ticket(true)
        .renegotiation(true)
        .enable_ocsp_stapling(true)
        .enable_signed_cert_timestamps(true)
        .grease_enabled(false)
        .permute_extensions(false)
        .psk_dhe_ke(true)
        .pre_shared_key(true)
        .curves_list(CLAUDE_TLS_CURVES)
        .key_shares(vec![KeyShare::X25519])
        .sigalgs_list(CLAUDE_TLS_SIGALGS)
        .cipher_list(CLAUDE_TLS_CIPHERS)
        .preserve_tls13_cipher_list(true)
        .aes_hw_override(true)
        .build()
}

fn build_wreq_client(timeout: Duration, redirect: RedirectMode) -> Result<Client, HttpClientError> {
    let mut builder = Client::builder()
        .tls_options(claude_tls_options())
        .http1_only()
        .gzip(true)
        .deflate(true)
        .brotli(true)
        .zstd(true)
        .timeout(timeout);
    if redirect == RedirectMode::None {
        builder = builder.redirect(Policy::none());
    }
    builder
        .build()
        .map_err(|e| HttpClientError::Build(e.to_string()))
}

fn extract_response_headers(map: &HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|val| (k.as_str().to_owned(), val.to_owned()))
        })
        .collect()
}

async fn read_bounded_body(
    resp: wreq::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpClientError> {
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream
        .next()
        .await
        .transpose()
        .map_err(|e| HttpClientError::Transport(e.to_string()))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(HttpClientError::BodyTooLarge(max_bytes));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}
