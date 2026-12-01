use std::sync::{Arc, RwLock};

use dyna_ci_core::{
    BoxFuture, CiError, Clock, GitHubApi, GitHubClient, HttpRequest, HttpResponse, HttpTransport,
    Registration,
};
use nacho_contracts::accounts::{AccountCredentialReq, AccountCredentialRes};
use nacho_contracts::http::{
    HttpRequest as NachoHttpRequest, HttpResponse as NachoHttpResponse,
};
use nacho_contracts::services;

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
        return Err(HostError::new("no_credential", "no GitHub credential"));
    }
    Ok(res.token)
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

    pub(crate) fn set_token(&self, token: String) {
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = token;
    }

    pub(crate) async fn refresh_token(&self) -> Result<String, HostError> {
        let tok = fetch_github_token(self.host.as_ref()).await?;
        self.set_token(tok.clone());
        Ok(tok)
    }

    fn current_token(&self) -> String {
        self.token.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    async fn send_once(&self, mut req: HttpRequest, token: &str) -> Result<HttpResponse, String> {
        if !token.is_empty() {
            req.headers
                .insert("Authorization".to_owned(), format!("Bearer {token}"));
        }
        let url = if req.query.is_empty() {
            format!("{}{}", self.api_base.trim_end_matches('/'), req.path)
        } else {
            format!(
                "{}{}?{}",
                self.api_base.trim_end_matches('/'),
                req.path,
                req.query
            )
        };
        let body = req
            .body
            .map(|b| String::from_utf8(b).map_err(|e| redact_token(&e.to_string(), token)))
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
                .map_err(|e| redact_token(&e.message, token))?;
        let resp_body = if res.status >= 400 {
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
}

fn redact_token(raw: &str, token: &str) -> String {
    if token.is_empty() {
        raw.to_owned()
    } else {
        raw.replace(token, "***")
    }
}

impl HttpTransport for NachoGitHubTransport {
    fn send<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, String>> {
        Box::pin(async move {
            let mut token = self.current_token();
            if token.is_empty() {
                token = self.refresh_token().await.unwrap_or_default();
            }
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
}

pub(crate) struct DynamicGitHubApi {
    transport: NachoGitHubTransport,
    client: GitHubClient<NachoGitHubTransport>,
}

impl DynamicGitHubApi {
    pub(crate) fn new(
        host: Arc<dyn Host>,
        clock: Arc<dyn Clock>,
        api_base: Option<String>,
    ) -> Self {
        let transport = NachoGitHubTransport::new(host, api_base);
        let client = GitHubClient::new("", transport.clone(), clock);
        Self { transport, client }
    }

    pub(crate) fn set_token(&self, token: String) {
        self.transport.set_token(token);
    }
}

impl GitHubApi for DynamicGitHubApi {
    fn delete_runner<'a>(&'a self, repo: &'a str, id: i64) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.client
                .delete_runner(repo, id)
                .await
                .map_err(|e| CiError::Other(e.to_string()))
        })
    }

    fn list_runners<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Registration>, CiError>> {
        Box::pin(async move {
            self.client
                .list_runners(repo)
                .await
                .map_err(|e| CiError::Other(e.to_string()))
        })
    }

    fn renew_lease<'a>(
        &'a self,
        repo: &'a str,
        until_secs: i64,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.client
                .renew_lease(repo, until_secs)
                .await
                .map_err(|e| CiError::Other(e.to_string()))
        })
    }
}
