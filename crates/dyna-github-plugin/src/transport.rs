use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use dyna_github_core::{BoxFuture, GitHubError, HttpRequest, HttpResponse, HttpTransport};
use nacho_contracts::accounts::{AccountCredentialReq, AccountCredentialRes};
use nacho_contracts::http::{
    HttpRequest as NachoHttpRequest, HttpResponse as NachoHttpResponse,
};
use nacho_contracts::services;
use serde_json::Value;

use crate::host::{Host, HostError, call_json};

const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_API_BASE: &str = "https://api.github.com";

pub(crate) async fn fetch_github_token<H: Host + ?Sized>(host: &H) -> Result<String, HostError> {
    let req = AccountCredentialReq {
        host: GITHUB_API_HOST.to_owned(),
        scopes: Vec::new(),
    };
    let res: AccountCredentialRes =
        call_json(host, services::GITHUB, "get_credential", &req).await?;
    if res.token.trim().is_empty() {
        return Err(HostError::new("unavailable", "GitHub is not connected"));
    }
    Ok(res.token)
}

pub(crate) fn redact_token(raw: &str, token: &str) -> String {
    if token.is_empty() {
        raw.to_owned()
    } else {
        raw.replace(token, "***")
    }
}

pub(crate) struct ApiResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

#[derive(Clone)]
pub(crate) struct NachoGitHubTransport {
    host: Arc<dyn Host>,
    token: Arc<RwLock<String>>,
    api_base: String,
}

impl NachoGitHubTransport {
    pub(crate) fn new(host: Arc<dyn Host>, api_base: Option<String>) -> Self {
        Self {
            host,
            token: Arc::new(RwLock::new(String::new())),
            api_base: api_base
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| GITHUB_API_BASE.to_owned()),
        }
    }

    pub(crate) fn set_cached_token(&self, token: String) {
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = token;
    }

    pub(crate) fn current_token(&self) -> String {
        self.token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) async fn refresh_token(&self) -> Result<String, HostError> {
        let tok = fetch_github_token(self.host.as_ref()).await?;
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = tok.clone();
        Ok(tok)
    }

    async fn ensure_token(&self) -> Result<String, HostError> {
        let current = self.current_token();
        if !current.is_empty() {
            return Ok(current);
        }
        self.refresh_token().await
    }

    async fn send_once(&self, mut req: HttpRequest, token: &str) -> Result<HttpResponse, GitHubError> {
        req.headers
            .entry("User-Agent".to_owned())
            .or_insert_with(|| "dyna-github".to_owned());
        if !token.is_empty() {
            req.headers
                .insert("Authorization".to_owned(), format!("Bearer {token}"));
        }
        let url = format!("{}{}", self.api_base.trim_end_matches('/'), req.path);
        let body = req
            .body
            .map(|b| {
                String::from_utf8(b)
                    .map_err(|e| GitHubError::Transport(redact_token(&e.to_string(), token)))
            })
            .transpose()?;
        let nacho_req = NachoHttpRequest {
            method: req.method,
            url,
            headers: req.headers,
            body,
        };
        let res: NachoHttpResponse =
            call_json(self.host.as_ref(), services::HTTP, "request", &nacho_req)
                .await
                .map_err(|e| GitHubError::Transport(redact_token(&e.message, token)))?;
        let resp_body = if res.status >= 400 || req.path == "/graphql" {
            redact_token(&res.body, token).into_bytes()
        } else {
            res.body.into_bytes()
        };
        Ok(HttpResponse {
            status: res.status,
            headers: res.headers,
            body: resp_body,
        })
    }

    pub(crate) async fn post_json(&self, path: &str, body: &Value) -> Result<(u16, String), HostError> {
        let token = self.ensure_token().await?;
        let payload = serde_json::to_vec(body)
            .map_err(|e| HostError::new("serialize", e.to_string()))?;
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        headers.insert("Accept".to_owned(), "application/vnd.github+json".to_owned());
        headers.insert("X-GitHub-Api-Version".to_owned(), "2022-11-28".to_owned());
        let req = HttpRequest {
            method: "POST".to_owned(),
            path: path.to_owned(),
            headers,
            body: Some(payload),
        };
        let res = self.send_with_retry(req, &token).await?;
        let text = String::from_utf8_lossy(&res.body).into_owned();
        Ok((res.status, text))
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        target: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, HostError> {
        let token = self.ensure_token().await?;
        let mut headers = BTreeMap::new();
        headers.insert(
            "Accept".to_owned(),
            "application/vnd.github+json".to_owned(),
        );
        headers.insert("X-GitHub-Api-Version".to_owned(), "2022-11-28".to_owned());
        let payload = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|e| HostError::new("serialize", e.to_string()))?;
        if payload.is_some() {
            headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        }
        let req = HttpRequest {
            method: method.to_owned(),
            path: target.to_owned(),
            headers,
            body: payload,
        };
        let res = self.send_with_retry(req, &token).await?;
        Ok(ApiResponse {
            status: res.status,
            headers: res.headers,
            body: String::from_utf8_lossy(&res.body).into_owned(),
        })
    }

    async fn send_with_retry(&self, req: HttpRequest, token: &str) -> Result<HttpResponse, HostError> {
        let res = self
            .send_once(req.clone(), token)
            .await
            .map_err(|e| HostError::new("github_failed", e.to_string()))?;
        if res.status == 401
            && let Ok(fresh) = self.refresh_token().await
            && fresh != token
        {
            return self
                .send_once(req, &fresh)
                .await
                .map_err(|e| HostError::new("github_failed", e.to_string()));
        }
        Ok(res)
    }
}

impl HttpTransport for NachoGitHubTransport {
    fn send<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, GitHubError>> {
        Box::pin(async move {
            let token = self
                .ensure_token()
                .await
                .map_err(|e| GitHubError::Transport(e.message))?;
            let res = self.send_once(req.clone(), &token).await?;
            if res.status == 401
                && let Ok(fresh) = self.refresh_token().await
                && fresh != token
            {
                return self.send_once(req, &fresh).await;
            }
            Ok(res)
        })
    }

    fn now_ms(&self) -> i64 {
        self.host.now_ms()
    }
}
