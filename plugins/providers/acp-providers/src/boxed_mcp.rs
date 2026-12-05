use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use axum::http::Uri;
use dyna_session_contracts::{
    BoxedRequestStatus, BoxedToolCall, TOPIC_BOXED_REQUEST_STATUS, TOPIC_BOXED_TOOL_CALL,
};
use nacho_contracts::tools::InvokeToolReq;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::host::{Host, HostError, decode, encode};
use crate::mcp::constant_time_eq;

pub(crate) const ISSUE: &str = "issue_boxed_run";
pub(crate) const REVOKE: &str = "revoke_boxed_run";
pub(crate) const AVAILABLE: &str = "boxed_tools_available";
pub(crate) const TOOL_EXCLUSIONS: &str = "boxed_tool_exclusions";
pub(crate) const ROUTE: &str = "/mcp/boxed/{sid}/{run_id}";
const MAX_TTL_MS: u64 = 7_200_000;
const MAX_RUNS: usize = 1024;

#[derive(Deserialize)]
pub(crate) struct IssueReq {
    #[serde(flatten)]
    run: RunKey,
    ttl_ms: u64,
    bearer_sha256: String,
    excluded_tools: Vec<String>,
}

impl IssueReq {
    fn validate(&self) -> Result<(), HostError> {
        if !valid_path_id(&self.run.session_id) || !valid_path_id(&self.run.run_id) {
            return Err(HostError::new(
                "invalid_input",
                "invalid boxed run or session ID",
            ));
        }
        if !(1..=MAX_TTL_MS).contains(&self.ttl_ms) {
            return Err(HostError::new("invalid_input", "invalid boxed MCP TTL"));
        }
        if self.bearer_sha256.len() != 64
            || !self
                .bearer_sha256
                .bytes()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        {
            return Err(HostError::new(
                "invalid_input",
                "boxed MCP bearer digest must be lowercase SHA-256 hex",
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize, Eq, Hash, PartialEq)]
pub(crate) struct RunKey {
    pub session_id: String,
    pub run_id: String,
}

#[derive(Serialize)]
pub(crate) struct Grant {
    url: String,
}

struct Run {
    bearer_sha256: String,
    expires: Instant,
    excluded_tools: Vec<String>,
}

pub(crate) struct BoxedRuns(Mutex<Option<HashMap<RunKey, Run>>>);

impl Default for BoxedRuns {
    fn default() -> Self {
        Self(Mutex::new(Some(HashMap::new())))
    }
}

impl BoxedRuns {
    pub(crate) fn issue(&self, base_url: &str, request: IssueReq) -> Result<Grant, HostError> {
        request.validate()?;
        let IssueReq {
            run,
            ttl_ms,
            bearer_sha256,
            excluded_tools,
        } = request;
        let now = Instant::now();
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let runs = state
            .as_mut()
            .ok_or_else(|| HostError::new("boxed_mcp_unavailable", "boxed MCP is shut down"))?;
        runs.retain(|_, run| run.expires > now);
        if runs.contains_key(&run) {
            return Err(HostError::new(
                "boxed_run_exists",
                "boxed MCP run already exists",
            ));
        }
        if runs.len() >= MAX_RUNS {
            return Err(HostError::new(
                "boxed_mcp_capacity",
                "too many boxed MCP runs",
            ));
        }
        let url = format!("{base_url}/mcp/boxed/{}/{}", run.session_id, run.run_id);
        runs.insert(
            run,
            Run {
                bearer_sha256,
                expires: now + Duration::from_millis(ttl_ms),
                excluded_tools,
            },
        );
        Ok(Grant { url })
    }

    pub(crate) fn authorize(&self, run: &RunKey, bearer: &str) -> Option<Vec<String>> {
        let state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let grant = state.as_ref()?.get(run)?;
        if grant.expires <= Instant::now() {
            return None;
        }
        let digest = format!("{:x}", Sha256::digest(bearer.as_bytes()));
        if !constant_time_eq(digest.as_bytes(), grant.bearer_sha256.as_bytes()) {
            return None;
        }
        Some(grant.excluded_tools.clone())
    }

    pub(crate) fn revoke(&self, run: &RunKey) {
        if let Some(runs) = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_mut()
        {
            runs.remove(run);
        }
    }

    pub(crate) fn revoke_session(&self, session_id: &str) {
        if let Some(runs) = self
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_mut()
        {
            runs.retain(|key, _| key.session_id != session_id);
        }
    }

    pub(crate) fn close(&self) {
        self.0.lock().unwrap_or_else(|err| err.into_inner()).take();
    }
}

pub(crate) fn base_url(raw: &str) -> Result<String, HostError> {
    let raw = raw.trim().trim_end_matches('/');
    let url = raw.parse::<Uri>().ok();
    if !url.is_some_and(|url| {
        matches!(url.scheme_str(), Some("http" | "https"))
            && url
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
            && url.path() == "/"
            && url.query().is_none()
    }) {
        return Err(HostError::new(
            "invalid_config",
            "boxed MCP base URL must be an HTTP(S) origin",
        ));
    }
    Ok(raw.to_owned())
}

pub(crate) async fn authorize_call<H: Host + ?Sized>(
    host: &H,
    req: &InvokeToolReq,
) -> Result<(), HostError> {
    let call = BoxedToolCall {
        session_id: req.session_id.clone(),
        tool_name: req.tool_name.clone(),
        arguments: req.arguments.clone(),
        denial: None,
    };
    let result = host.emit(TOPIC_BOXED_TOOL_CALL, encode(&call)?).await?;
    match decode::<BoxedToolCall>(result)?.denial {
        Some(denial) => Err(HostError::new("tool_excluded", denial)),
        None => Ok(()),
    }
}

pub(crate) async fn request_status<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    params: Value,
) -> Result<Value, HostError> {
    #[derive(Deserialize)]
    struct Params {
        id: String,
    }

    let Params { id } = decode(params)?;
    let query = BoxedRequestStatus {
        session_id: session_id.to_owned(),
        id,
        outcome: None,
    };
    let reply = host
        .emit(TOPIC_BOXED_REQUEST_STATUS, encode(&query)?)
        .await?;
    let status: BoxedRequestStatus = decode(reply)?;
    if status.session_id != query.session_id || status.id != query.id {
        return Err(HostError::new(
            "request_status_mismatch",
            "Request status did not match this query.",
        ));
    }
    let outcome = status.outcome.ok_or_else(|| {
        HostError::new(
            "request_status_unavailable",
            "Request status is unavailable.",
        )
    })?;
    encode(&outcome)
}

fn valid_path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 160
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
}
