use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::json;
use thiserror::Error;

use crate::traits::{BoxFuture, CiError, Clock, GitHubApi};
use crate::types::{LEASE_VARIABLE, Registration};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

pub trait HttpTransport: Send + Sync {
    fn send<'a>(&'a self, req: HttpRequest) -> BoxFuture<'a, Result<HttpResponse, String>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GitHubError {
    #[error("GitHub request budget: paused")]
    Paused,

    #[error("GitHub HTTP {status}: {message}")]
    Http { status: u16, message: String },

    #[error("GitHub transport error: {0}")]
    Transport(String),

    #[error("GitHub decode error: {0}")]
    Decode(String),
}

#[derive(Default)]
struct GitHubState {
    paused_until_secs: i64,
    etags: BTreeMap<String, (String, Vec<Registration>)>,
}

pub struct GitHubClient<T: HttpTransport> {
    token: String,
    transport: T,
    clock: Arc<dyn Clock>,
    state: Mutex<GitHubState>,
}

struct ReqParams<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    body: Option<Vec<u8>>,
    etag: Option<&'a str>,
}

impl<T: HttpTransport> GitHubClient<T> {
    pub fn new(token: impl Into<String>, transport: T, clock: Arc<dyn Clock>) -> Self {
        Self {
            token: token.into(),
            transport,
            clock,
            state: Mutex::new(GitHubState::default()),
        }
    }

    pub async fn delete_runner(&self, repo: &str, id: i64) -> Result<(), GitHubError> {
        let path = format!("/repos/{repo}/actions/runners/{id}");
        let req = ReqParams {
            method: "DELETE",
            path: &path,
            query: "",
            body: None,
            etag: None,
        };
        match self.request(req).await {
            Ok(_) => Ok(()),
            Err(GitHubError::Http { status: 404, .. }) => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub async fn list_runners(&self, repo: &str) -> Result<Vec<Registration>, GitHubError> {
        let cached = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .etags
            .get(repo)
            .cloned();
        let etag = cached.as_ref().map(|(e, _)| e.as_str());
        let path = format!("/repos/{repo}/actions/runners");
        let res = self
            .request(ReqParams {
                method: "GET",
                path: &path,
                query: "per_page=100",
                body: None,
                etag,
            })
            .await?;
        if res.status == 304 {
            return Ok(cached.map_or_else(Vec::new, |(_, runners)| runners));
        }
        #[derive(Deserialize)]
        struct RunnersBody {
            #[serde(default)]
            runners: Vec<Registration>,
        }
        let parsed: RunnersBody = serde_json::from_slice(&res.body)
            .map_err(|err| GitHubError::Decode(err.to_string()))?;
        let new_etag = header_ci(&res.headers, "etag").unwrap_or("").to_owned();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .etags
            .insert(repo.to_owned(), (new_etag, parsed.runners.clone()));
        Ok(parsed.runners)
    }

    pub async fn renew_lease(&self, repo: &str, until_secs: i64) -> Result<(), GitHubError> {
        let payload = serde_json::to_vec(&json!({
            "name": LEASE_VARIABLE,
            "value": until_secs.to_string(),
        }))
        .map_err(|err| GitHubError::Decode(err.to_string()))?;
        let base = format!("/repos/{repo}/actions/variables");
        let patch_path = format!("{base}/{LEASE_VARIABLE}");
        let patch_req = ReqParams {
            method: "PATCH",
            path: &patch_path,
            query: "",
            body: Some(payload.clone()),
            etag: None,
        };
        match self.request(patch_req).await {
            Ok(_) => Ok(()),
            Err(GitHubError::Http { status: 404, .. }) => {
                self.request(ReqParams {
                    method: "POST",
                    path: &base,
                    query: "",
                    body: Some(payload),
                    etag: None,
                })
                .await?;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn request(&self, params: ReqParams<'_>) -> Result<HttpResponse, GitHubError> {
        let paused = self.clock.now_secs()
            < self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .paused_until_secs;
        if paused {
            return Err(GitHubError::Paused);
        }
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_owned(), format!("Bearer {}", self.token));
        headers.insert(
            "Accept".to_owned(),
            "application/vnd.github+json".to_owned(),
        );
        headers.insert("X-GitHub-Api-Version".to_owned(), "2022-11-28".to_owned());
        if let Some(tag) = params.etag
            && !tag.is_empty()
        {
            headers.insert("If-None-Match".to_owned(), tag.to_owned());
        }
        let req = HttpRequest {
            method: params.method.to_owned(),
            path: params.path.to_owned(),
            query: params.query.to_owned(),
            headers,
            body: params.body,
        };
        let res = self
            .transport
            .send(req)
            .await
            .map_err(|err| GitHubError::Transport(self.redact(&err)))?;
        self.observe(&res.headers, res.status);
        if res.status >= 400 {
            #[derive(Deserialize, Default)]
            struct ErrBody {
                #[serde(default)]
                message: String,
            }
            let parsed: ErrBody = serde_json::from_slice(&res.body).unwrap_or_default();
            return Err(GitHubError::Http {
                status: res.status,
                message: self.redact(&parsed.message),
            });
        }
        Ok(res)
    }

    fn observe(&self, headers: &BTreeMap<String, String>, status: u16) {
        let now = self.clock.now_secs();
        let mut until = now;
        if let (Some(lim_s), Some(rem_s)) = (
            header_ci(headers, "x-ratelimit-limit"),
            header_ci(headers, "x-ratelimit-remaining"),
        ) && let (Ok(limit), Ok(remaining)) = (lim_s.parse::<i64>(), rem_s.parse::<i64>())
            && limit > 0
            && remaining * 5 < limit
        {
            until = now + 600;
            if let Some(reset_s) = header_ci(headers, "x-ratelimit-reset")
                && let Ok(reset) = reset_s.parse::<i64>()
                && reset > until
            {
                until = reset;
            }
        }
        if matches!(status, 403 | 429)
            && let Some(ra_s) = header_ci(headers, "retry-after")
            && let Ok(secs) = ra_s.parse::<i64>()
        {
            let at = now + secs;
            if at > until {
                until = at;
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if until > st.paused_until_secs {
            st.paused_until_secs = until;
        }
    }

    fn redact(&self, raw: &str) -> String {
        if self.token.is_empty() {
            raw.to_owned()
        } else {
            raw.replace(&self.token, "***")
        }
    }
}

impl<T: HttpTransport + 'static> GitHubApi for GitHubClient<T> {
    fn delete_runner<'a>(&'a self, repo: &'a str, id: i64) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.delete_runner(repo, id)
                .await
                .map_err(|err| CiError::Other(err.to_string()))
        })
    }

    fn list_runners<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Registration>, CiError>> {
        Box::pin(async move {
            self.list_runners(repo)
                .await
                .map_err(|err| CiError::Other(err.to_string()))
        })
    }

    fn renew_lease<'a>(
        &'a self,
        repo: &'a str,
        until_secs: i64,
    ) -> BoxFuture<'a, Result<(), CiError>> {
        Box::pin(async move {
            self.renew_lease(repo, until_secs)
                .await
                .map_err(|err| CiError::Other(err.to_string()))
        })
    }
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}
