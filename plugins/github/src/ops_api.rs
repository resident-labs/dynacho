use std::collections::BTreeMap;
use std::sync::Arc;

use dyna_github_core::{OutsideOrigin, wrap_outside};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::gate::check_scope;
use crate::host::{Host, HostError, decode, encode};
use crate::ops::PluginState;
use crate::ops_open::{ExecuteApprovedReq, KIND_PR_OPEN, check_requested_by, execute_open};
use crate::ready;
use crate::rest::{Normalised, classify, normalise};
use crate::transport::ApiResponse;

const BODY_CAP: usize = 100 * 1024;

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredArgs {
    Ready(ready::ReadyArgs),
    Rest(Normalised),
}

pub(crate) async fn execute_approved(
    state: &PluginState,
    host: Arc<dyn Host>,
    approved: ExecuteApprovedReq,
) -> Result<Value, HostError> {
    if approved.kind == KIND_PR_OPEN {
        return encode(&execute_open(state, host, approved).await?);
    }
    check_requested_by(&approved)?;
    let stored = match decode::<StoredArgs>(approved.args.clone())? {
        StoredArgs::Ready(args) => return ready::execute(state, host, approved, args).await,
        StoredArgs::Rest(stored) => stored,
    };
    let norm = normalise(
        &stored.method,
        &stored.path,
        &json!(stored.query),
        &stored.body,
    )?;
    let class = classify(&norm, "");
    let in_kind = approved.kind == format!("github.{}", class.group)
        || approved
            .kind
            .starts_with(&format!("github.{}.", class.group));
    if !in_kind || class.opens_pr() || class.group == "read" {
        return Err(HostError::new(
            "forbidden",
            format!("kind '{}' does not match the stored request", approved.kind),
        ));
    }
    if norm.method != "GET" {
        check_scope(host.as_ref(), &approved.room_id, &norm).await?;
    }
    send(state, host, &norm).await
}

pub(crate) async fn send(
    state: &PluginState,
    host: Arc<dyn Host>,
    norm: &Normalised,
) -> Result<Value, HostError> {
    let transport = state.transport(host);
    let body = (!norm.body.is_null()).then_some(&norm.body);
    let response = transport
        .request(&norm.method, &norm.target(), body)
        .await?;
    state.sync_token_from(&transport);
    if response.status >= 400 {
        let shaped = shape(&response);
        return Err(HostError::new(
            "github_failed",
            format!(
                "GitHub HTTP {}: {}",
                response.status,
                shaped["body"].as_str().unwrap_or("")
            ),
        ));
    }
    Ok(shape(&response))
}

pub(crate) fn shape(response: &ApiResponse) -> Value {
    let mut text = response.body.clone();
    let truncated = text.len() > BODY_CAP;
    if truncated {
        let mut end = BODY_CAP;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    let origin = OutsideOrigin::GitHub(author_of(&response.body));
    let mut out = json!({ "status": response.status, "body": wrap_outside(&origin, &text) });
    if truncated {
        out["note"] = json!("the response was cut at 100 KB; ask for the next page with `next`");
    }
    if let Some(next) = next_link(&response.headers) {
        out["next"] = json!(next);
    }
    out
}

fn author_of(body: &str) -> String {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    ["user", "author", "owner"]
        .iter()
        .find_map(|key| {
            parsed
                .pointer(&format!("/{key}/login"))
                .and_then(Value::as_str)
        })
        .filter(|login| {
            !login.is_empty()
                && login
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '[' | ']'))
        })
        .unwrap_or("github")
        .to_owned()
}

fn next_link(headers: &BTreeMap<String, String>) -> Option<String> {
    let link = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("link"))?
        .1;
    link.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        rel.contains("rel=\"next\"").then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
    })
}
