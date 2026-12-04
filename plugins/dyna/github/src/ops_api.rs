use std::collections::BTreeMap;
use std::sync::Arc;

use dyna_github_core::{OutsideOrigin, wrap_outside};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::gate::check_scope;
use crate::host::{Host, HostError, decode, encode};
use crate::ops::PluginState;
use crate::ops_open::{ExecuteApprovedReq, KIND_PR_OPEN, check_requested_by, execute_open};
use crate::ready;
use crate::rest::{Normalised, classify, normalise};
use crate::transport::ApiResponse;

const BODY_CAP: usize = 100 * 1024;
const PR_BODY_CAP: usize = 4 * 1024;
const PR_LOGIN_CAP: usize = 64;
const PR_ERROR_MESSAGE_CAP: usize = 256;
const PR_TEXT_FIELDS: [(&str, usize); 8] = [
    ("title", 300),
    ("html_url", 384),
    ("state", 32),
    ("mergeable_state", 32),
    ("merged_at", 32),
    ("created_at", 32),
    ("updated_at", 32),
    ("closed_at", 32),
];

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum StoredArgs {
    Ready(ready::ReadyArgs),
    PrEdit { pr_edit: Normalised },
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
    let (stored, pr_edit) = match decode::<StoredArgs>(approved.args.clone())? {
        StoredArgs::Ready(args) => return ready::execute(state, host, approved, args).await,
        StoredArgs::PrEdit { pr_edit } => (pr_edit, true),
        StoredArgs::Rest(stored) => (stored, false),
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
    if pr_edit {
        let (Some(repo), Some(number)) = (norm.repo(), class.number) else {
            return Err(invalid_pr_edit());
        };
        if class.group != "edit" || norm.method != "PATCH" {
            return Err(invalid_pr_edit());
        }
        let response = fetch(state, host, &norm).await?;
        if (200..=299).contains(&response.status) {
            let url = format!("https://github.com/{repo}/pull/{number}");
            return Ok(json!({ "status": response.status, "number": number, "url": url }));
        }
        return shape(&response);
    }
    send(state, host, &norm).await
}

fn invalid_pr_edit() -> HostError {
    HostError::new(
        "forbidden",
        "stored PR edit must name a pull request and an edit",
    )
}

pub(crate) async fn fetch(
    state: &PluginState,
    host: Arc<dyn Host>,
    norm: &Normalised,
) -> Result<ApiResponse, HostError> {
    let transport = state.transport(host);
    let body = (!norm.body.is_null()).then_some(&norm.body);
    let response = transport
        .request(&norm.method, &norm.target(), body)
        .await?;
    state.sync_token_from(&transport);
    Ok(response)
}

pub(crate) async fn send(
    state: &PluginState,
    host: Arc<dyn Host>,
    norm: &Normalised,
) -> Result<Value, HostError> {
    let response = fetch(state, host, norm).await?;
    shape(&response)
}

pub(crate) fn shape_pr(response: &ApiResponse, include_body: bool) -> Result<Value, HostError> {
    let parsed = serde_json::from_str::<Value>(&response.body);
    let failed = |detail: Option<&str>| {
        let status = response.status;
        let message = match detail {
            Some(detail) => format!("GitHub HTTP {status}: {detail}"),
            None => format!("GitHub HTTP {status}"),
        };
        HostError::new("github_failed", message)
    };
    if response.status >= 400 {
        let detail = parsed
            .ok()
            .and_then(|payload| {
                let text = payload.get("message")?.as_str()?;
                (!text.is_empty()).then(|| clip_pr_text(text, PR_ERROR_MESSAGE_CAP))
            })
            .map(|text| wrap_outside(&OutsideOrigin::GitHub("github".to_owned()), &text));
        return Err(failed(detail.as_deref()));
    }
    let parsed = parsed.map_err(|_| failed(Some("unexpected non-JSON PR payload")))?;
    let map = parsed
        .as_object()
        .ok_or_else(|| failed(Some("unexpected non-object PR payload")))?;
    let author = author_of(&parsed);
    let origin = OutsideOrigin::GitHub(
        if author.len() <= PR_LOGIN_CAP {
            author
        } else {
            "github"
        }
        .to_owned(),
    );
    let text = Value::Object(compact_pr_map(map, include_body)).to_string();
    Ok(json!({ "status": response.status, "body": wrap_outside(&origin, &text) }))
}

fn clip_pr_text(text: &str, max_bytes: usize) -> String {
    let mut bytes = 0;
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        bytes += match ch {
            '\u{0000}'..='\u{001f}' => 7,
            '"' | '\\' => 4,
            '<' => 3,
            _ => ch.len_utf8(),
        };
        if bytes > max_bytes {
            return format!("{}…", &text[..end]);
        }
        if bytes + '…'.len_utf8() <= max_bytes {
            end = index + ch.len_utf8();
        }
    }
    text.to_owned()
}

fn compact_pr_scalars(map: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in [
        "number",
        "commits",
        "additions",
        "deletions",
        "changed_files",
    ] {
        if let Some(number) = map.get(key).and_then(Value::as_u64) {
            out.insert(key.to_owned(), json!(number));
        }
    }
    for key in ["draft", "merged", "mergeable"] {
        if let Some(flag) = map.get(key).and_then(Value::as_bool) {
            out.insert(key.to_owned(), json!(flag));
        }
    }
    for (key, cap) in PR_TEXT_FIELDS {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            out.insert(key.to_owned(), json!(clip_pr_text(text, cap)));
        }
    }
    out
}

fn compact_pr_map(map: &Map<String, Value>, include_body: bool) -> Map<String, Value> {
    let mut out = compact_pr_scalars(map);
    if let Some(body) = map.get("body").and_then(Value::as_str) {
        out.insert("body_bytes".to_owned(), json!(body.len()));
        if include_body {
            out.insert("body".to_owned(), json!(clip_pr_text(body, PR_BODY_CAP)));
        }
    }
    if let Some(login) = map
        .get("user")
        .and_then(|user| user.get("login"))
        .and_then(Value::as_str)
    {
        out.insert(
            "user".to_owned(),
            json!({ "login": clip_pr_text(login, PR_LOGIN_CAP) }),
        );
    }
    if let Some(login) = map
        .get("merged_by")
        .and_then(|user| user.get("login"))
        .and_then(Value::as_str)
    {
        out.insert(
            "merged_by".to_owned(),
            json!(clip_pr_text(login, PR_LOGIN_CAP)),
        );
    }
    for side in ["head", "base"] {
        if let Some(compact) = map.get(side).and_then(compact_pr_ref) {
            out.insert(side.to_owned(), compact);
        }
    }
    if let Some(labels) = map.get("labels").and_then(Value::as_array) {
        let items: Vec<_> = labels
            .iter()
            .take(10)
            .filter_map(|item| item.get("name").and_then(Value::as_str))
            .map(|name| clip_pr_text(name, 64))
            .collect();
        if !items.is_empty() {
            out.insert("labels".to_owned(), json!(items));
        }
    }
    out
}

fn compact_pr_ref(side: &Value) -> Option<Value> {
    let mut compact = Map::new();
    if let Some(branch) = side.get("ref").and_then(Value::as_str) {
        compact.insert("ref".to_owned(), json!(clip_pr_text(branch, 384)));
    }
    if let Some(sha) = side.get("sha").and_then(Value::as_str)
        && matches!(sha.len(), 40 | 64)
        && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        compact.insert("sha".to_owned(), json!(sha));
    }
    if let Some(full_name) = side.pointer("/repo/full_name").and_then(Value::as_str) {
        compact.insert(
            "repo".to_owned(),
            json!({ "full_name": clip_pr_text(full_name, 192) }),
        );
    }
    (!compact.is_empty()).then_some(Value::Object(compact))
}

pub(crate) fn shape_log(
    response: &ApiResponse,
    window: crate::gate_read::LogWindow,
) -> Result<Value, HostError> {
    use crate::gate_read::LogWindow;

    if !(200..300).contains(&response.status) {
        return shape(response);
    }
    let text = &response.body;
    let (start, end) = match window {
        LogWindow::Offset(start) => {
            if !text.is_char_boundary(start) {
                return Err(HostError::new(
                    "invalid",
                    "log offset is not a UTF-8 boundary within the log",
                ));
            }
            (
                start,
                text.floor_char_boundary(start.saturating_add(BODY_CAP).min(text.len())),
            )
        }
        LogWindow::Tail => (
            text.ceil_char_boundary(text.len().saturating_sub(BODY_CAP)),
            text.len(),
        ),
    };
    let mut out = json!({
        "status": response.status,
        "body": wrap_outside(&OutsideOrigin::GitHub("github".to_owned()), &text[start..end]),
        "offset": start,
    });
    if end < text.len() {
        out["next_offset"] = json!(end);
    }
    Ok(out)
}

pub(crate) fn shape(response: &ApiResponse) -> Result<Value, HostError> {
    let mut text = response.body.clone();
    let truncated = text.len() > BODY_CAP;
    if truncated {
        let mut end = BODY_CAP;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    let parsed: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let origin = OutsideOrigin::GitHub(author_of(&parsed).to_owned());
    let wrapped = wrap_outside(&origin, &text);
    if response.status >= 400 {
        return Err(HostError::new(
            "github_failed",
            format!("GitHub HTTP {}: {wrapped}", response.status),
        ));
    }
    let mut out = json!({ "status": response.status, "body": wrapped });
    if truncated {
        out["note"] = json!("the response was cut at 100 KB; ask for the next page with `next`");
    }
    if let Some(next) = next_link(&response.headers) {
        out["next"] = json!(next);
    }
    Ok(out)
}

fn author_of(parsed: &Value) -> &str {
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
