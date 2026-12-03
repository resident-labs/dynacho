use std::collections::BTreeMap;
use std::sync::Arc;

use dyna_github_core::{OutsideOrigin, wrap_outside};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::gate::check_scope;
use crate::host::{Host, HostError, decode, encode};
use crate::ops::PluginState;
use crate::ops_open::{ExecuteApprovedReq, KIND_PR_OPEN, check_requested_by, execute_open};
use crate::ready;
use crate::rest::{Normalised, classify, normalise};
use crate::transport::ApiResponse;

const BODY_CAP: usize = 100 * 1024;
const PR_OUTPUT_CAP: usize = 8 * 1024;
const PR_MAX_LABELS: usize = 10;
const PR_LABEL_CAP: usize = 64;
const PR_TITLE_CAP: usize = 300;
const PR_ERROR_MESSAGE_CAP: usize = 256;
const PR_SCALAR_KEYS: [&str; 15] = [
    "number",
    "html_url",
    "state",
    "draft",
    "merged",
    "merged_at",
    "mergeable",
    "mergeable_state",
    "commits",
    "additions",
    "deletions",
    "changed_files",
    "created_at",
    "updated_at",
    "closed_at",
];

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
    let github = OutsideOrigin::GitHub("github".to_owned());
    if response.status >= 400 {
        let mut message = format!("GitHub HTTP {}", response.status);
        if let Ok(payload) = parsed
            && let Some(detail) = payload.get("message").and_then(Value::as_str)
            && !detail.is_empty()
        {
            let (short, _) = clip_utf8(detail, PR_ERROR_MESSAGE_CAP);
            message.push_str(": ");
            message.push_str(&wrap_outside(&github, &short));
        }
        return Err(HostError::new("github_failed", message));
    }
    let malformed = |error| {
        Ok(render_pr(
            response.status,
            &github,
            &json!({ "error": error }),
        ))
    };
    let Ok(parsed) = parsed else {
        return malformed("unexpected non-JSON PR payload");
    };
    let Some(map) = parsed.as_object() else {
        return malformed("unexpected non-object PR payload");
    };
    let login = author_of(&parsed);
    let origin = if login.len() <= 64 {
        OutsideOrigin::GitHub(login.to_owned())
    } else {
        github.clone()
    };
    let mut out = compact_pr_map(&parsed, map);
    let body = include_body
        .then(|| map.get("body").and_then(Value::as_str))
        .flatten();
    fit_pr_output(response.status, &origin, &mut out, body);
    let rendered = render_pr(response.status, &origin, &Value::Object(out));
    if rendered.to_string().len() > PR_OUTPUT_CAP {
        return malformed("PR metadata exceeds the output limit");
    }
    Ok(rendered)
}

fn render_pr(status: u16, origin: &OutsideOrigin, payload: &Value) -> Value {
    let text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    json!({
        "status": status,
        "body": wrap_outside(origin, &text),
    })
}

fn rendered_pr_len(status: u16, origin: &OutsideOrigin, out: &Map<String, Value>) -> usize {
    render_pr(status, origin, &Value::Object(out.clone()))
        .to_string()
        .len()
}

fn clip_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}…", &text[..end]), true)
}

fn compact_pr_map(parsed: &Value, map: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in PR_SCALAR_KEYS {
        if let Some(value) = map.get(key)
            && (value.is_string() || value.is_number() || value.is_boolean())
        {
            out.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(title) = map.get("title").and_then(Value::as_str) {
        let (clipped, _) = clip_utf8(title, PR_TITLE_CAP);
        out.insert("title".to_owned(), json!(clipped));
    }
    if let Some(body) = map.get("body").and_then(Value::as_str)
        && !body.is_empty()
    {
        out.insert("body_bytes".to_owned(), json!(body.len()));
    }
    if let Some(login) = parsed.pointer("/user/login").and_then(Value::as_str) {
        out.insert("user".to_owned(), json!({ "login": login }));
    }
    if let Some(login) = parsed.pointer("/merged_by/login").and_then(Value::as_str) {
        out.insert("merged_by".to_owned(), json!(login));
    }
    for side in ["head", "base"] {
        if let Some(compact) = compact_pr_ref(map.get(side)) {
            out.insert(side.to_owned(), compact);
        }
    }
    copy_pr_labels(map, &mut out);
    out
}

fn fit_pr_output(
    status: u16,
    origin: &OutsideOrigin,
    out: &mut Map<String, Value>,
    body: Option<&str>,
) {
    if let Some(raw_body) = body {
        fit_pr_field(status, origin, out, ("body", "body_truncated", raw_body));
    }
    if rendered_pr_len(status, origin, out) > PR_OUTPUT_CAP {
        trim_pr_labels(status, origin, out);
    }
    if rendered_pr_len(status, origin, out) > PR_OUTPUT_CAP
        && let Some(title) = out.get("title").and_then(Value::as_str).map(str::to_owned)
    {
        fit_pr_field(status, origin, out, ("title", "title_truncated", &title));
    }
}

fn fit_pr_field(
    status: u16,
    origin: &OutsideOrigin,
    out: &mut Map<String, Value>,
    field: (&str, &str, &str),
) {
    let (key, flag, raw) = field;
    if raw.len() <= PR_OUTPUT_CAP {
        out.insert(key.to_owned(), json!(raw));
        if rendered_pr_len(status, origin, out) <= PR_OUTPUT_CAP {
            return;
        }
    }
    out.insert(flag.to_owned(), json!(true));
    let mut lo = 0usize;
    let mut hi = raw.len().min(PR_OUTPUT_CAP);
    let mut best: Option<usize> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let mut end = mid;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        out.insert(key.to_owned(), json!(format!("{}…", &raw[..end])));
        if rendered_pr_len(status, origin, out) <= PR_OUTPUT_CAP {
            best = Some(end);
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    match best {
        Some(end) => {
            out.insert(key.to_owned(), json!(format!("{}…", &raw[..end])));
        }
        None => {
            out.remove(key);
        }
    }
}

fn trim_pr_labels(status: u16, origin: &OutsideOrigin, out: &mut Map<String, Value>) {
    let Some(mut labels) = out.remove("labels").and_then(|v| v.as_array().cloned()) else {
        return;
    };
    out.insert("labels_truncated".to_owned(), json!(true));
    while !labels.is_empty() {
        labels.pop();
        if !labels.is_empty() {
            out.insert("labels".to_owned(), Value::Array(labels.clone()));
        } else {
            out.remove("labels");
        }
        if rendered_pr_len(status, origin, out) <= PR_OUTPUT_CAP {
            return;
        }
    }
}

fn compact_pr_ref(side: Option<&Value>) -> Option<Value> {
    let obj = side?.as_object()?;
    let mut compact = Map::new();
    for key in ["ref", "sha"] {
        if let Some(value) = obj.get(key).and_then(Value::as_str) {
            compact.insert(key.to_owned(), json!(value));
        }
    }
    if let Some(full_name) = obj
        .get("repo")
        .and_then(|repo| repo.get("full_name"))
        .and_then(Value::as_str)
    {
        compact.insert("repo".to_owned(), json!({ "full_name": full_name }));
    }
    (!compact.is_empty()).then_some(Value::Object(compact))
}

fn copy_pr_labels(map: &Map<String, Value>, out: &mut Map<String, Value>) {
    let Some(arr) = map.get("labels").and_then(Value::as_array) else {
        return;
    };
    let mut truncated = arr.len() > PR_MAX_LABELS;
    let mut items = Vec::new();
    for item in arr.iter().take(PR_MAX_LABELS) {
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            let (clipped, cut) = clip_utf8(name, PR_LABEL_CAP);
            truncated |= cut;
            items.push(json!(clipped));
        }
    }
    if !items.is_empty() {
        out.insert("labels".to_owned(), Value::Array(items));
    }
    if truncated {
        out.insert("labels_truncated".to_owned(), json!(true));
    }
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
