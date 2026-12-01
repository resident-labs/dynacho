use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::host::HostError;
use crate::open_gate::takes_name;

const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];
const EDIT_KEYS: [&str; 6] = ["title", "body", "labels", "assignees", "milestone", "draft"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Normalised {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Classified {
    pub group: &'static str,
    pub number: Option<i64>,
}

impl Classified {
    pub(crate) fn kind(&self, owned: bool) -> String {
        if self.number.is_some() && !owned {
            format!("github.{}.foreign", self.group)
        } else {
            format!("github.{}", self.group)
        }
    }

    pub(crate) fn opens_pr(&self) -> bool {
        self.group.starts_with("pr-open")
    }
}

impl Normalised {
    pub(crate) fn segments(&self) -> Vec<&str> {
        self.path[1..].split('/').collect()
    }

    pub(crate) fn repo(&self) -> Option<String> {
        match self.segments().as_slice() {
            ["repos", owner, name, ..] => Some(format!("{owner}/{name}")),
            _ => None,
        }
    }

    pub(crate) fn target(&self) -> String {
        if self.query.is_empty() {
            return self.path.clone();
        }
        let pairs: Vec<String> = self
            .query
            .iter()
            .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
            .collect();
        format!("{}?{}", self.path, pairs.join("&"))
    }
}

fn urlencode(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn invalid(message: impl Into<String>) -> HostError {
    HostError::new("invalid", message)
}

pub(crate) fn normalise(
    method: &str,
    path: &str,
    query: &Value,
    body: &Value,
) -> Result<Normalised, HostError> {
    let method = method.to_ascii_uppercase();
    if !METHODS.contains(&method.as_str()) {
        return Err(invalid(format!(
            "method must be one of {}",
            METHODS.join(", ")
        )));
    }
    Ok(Normalised {
        method,
        path: normalise_path(path)?,
        query: normalise_query(query)?,
        body: body.clone(),
    })
}

fn normalise_query(query: &Value) -> Result<BTreeMap<String, String>, HostError> {
    let mut out = BTreeMap::new();
    let Some(map) = query.as_object() else {
        return if query.is_null() {
            Ok(out)
        } else {
            Err(invalid("query must be an object of strings"))
        };
    };
    for (key, value) in map {
        let text = match value {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => return Err(invalid(format!("query value for '{key}' must be a scalar"))),
        };
        out.insert(key.clone(), text);
    }
    Ok(out)
}

fn normalise_path(path: &str) -> Result<String, HostError> {
    if !path.starts_with('/') || path.contains(['?', '#', '\\']) {
        return Err(invalid(
            "path must start with / and carry no scheme, host, query or fragment; use the query map",
        ));
    }
    let mut segs: Vec<String> = path[1..].split('/').map(str::to_owned).collect();
    let in_contents = segs.len() > 4 && segs[0] == "repos" && segs[3] == "contents";
    for (index, seg) in segs.iter().enumerate() {
        check_segment(seg, in_contents && index > 3)?;
    }
    lowercase_names(&mut segs)?;
    Ok(format!("/{}", segs.join("/")))
}

fn check_segment(seg: &str, allow_percent: bool) -> Result<(), HostError> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err(invalid("path has an empty, . or .. segment"));
    }
    if !seg.chars().all(|c| c.is_ascii_graphic()) {
        return Err(invalid("path has whitespace or non-ASCII characters"));
    }
    if !seg.contains('%') {
        return Ok(());
    }
    if !allow_percent {
        return Err(invalid(
            "percent escapes are only allowed inside contents/<path>",
        ));
    }
    check_escapes(seg)
}

fn check_escapes(seg: &str) -> Result<(), HostError> {
    let bytes = seg.as_bytes();
    let well_formed = bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'%')
        .all(|(index, _)| {
            bytes
                .get(index + 1..index + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        });
    if !well_formed {
        return Err(invalid("malformed percent escape"));
    }
    let dotted = seg.to_ascii_lowercase().replace("%2e", ".");
    if dotted == "." || dotted == ".." {
        return Err(invalid("path has an encoded . or .. segment"));
    }
    Ok(())
}

fn lowercase_names(segs: &mut [String]) -> Result<(), HostError> {
    let count = match segs.first().map(String::as_str) {
        Some("repos") if segs.len() >= 3 => 2,
        Some("orgs" | "users") if segs.len() >= 2 => 1,
        _ => return Ok(()),
    };
    for seg in &mut segs[1..=count] {
        let valid = seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !valid {
            return Err(invalid(
                "owner and repository may only use letters, digits, . _ and -",
            ));
        }
        seg.make_ascii_lowercase();
    }
    Ok(())
}

fn plain(group: &'static str) -> Classified {
    Classified {
        group,
        number: None,
    }
}

pub(crate) fn classify(req: &Normalised, session_name: &str) -> Classified {
    let segs = req.segments();
    if segs == ["graphql"] {
        return plain("other");
    }
    if req.method == "GET" {
        return plain(if segs.len() >= 3 && segs[0] == "repos" {
            "read"
        } else {
            "read-other"
        });
    }
    let body = match &req.body {
        Value::Null => None,
        Value::Object(map) => Some(map),
        _ => return plain("other"),
    };
    match segs.as_slice() {
        ["repos", _, _, rest @ ..] => classify_repo(&req.method, rest, body, session_name),
        ["orgs" | "users", _, "projectsV2", ..]
            if matches!(req.method.as_str(), "POST" | "PATCH") =>
        {
            plain("projects")
        }
        _ if req.method == "DELETE" => plain("delete"),
        _ => plain("other"),
    }
}

fn is_number(seg: &str) -> bool {
    !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit())
}

fn classify_repo(
    method: &str,
    rest: &[&str],
    body: Option<&Map<String, Value>>,
    name: &str,
) -> Classified {
    let number = match rest {
        ["issues" | "pulls", n, ..] if is_number(n) => n.parse().ok(),
        _ => None,
    };
    let shape: Vec<&str> = rest
        .iter()
        .map(|seg| if is_number(seg) { "#" } else { *seg })
        .collect();
    let group = match method {
        "POST" => post_group(&shape, body, name),
        "PATCH" => patch_group(&shape, body),
        "PUT" => put_group(&shape),
        "DELETE" => delete_group(&shape),
        _ => "other",
    };
    Classified { group, number }
}

fn post_group(shape: &[&str], body: Option<&Map<String, Value>>, name: &str) -> &'static str {
    match shape {
        ["pulls"] => pr_group(body, name),
        ["issues"]
        | ["pulls", "#", "requested_reviewers"]
        | ["issues", "#", "labels"]
        | ["labels"] => "edit",
        ["issues" | "pulls", "#", "comments"] | ["pulls", "#", "comments", "#", "replies"] => {
            "comment"
        }
        ["pulls", "#", "reviews"] | ["pulls", "#", "reviews", "#", "events"] => review_group(body),
        ["merges"] => "merge",
        ["git", "blobs" | "trees" | "commits"] => "contents",
        ["git", "refs"] => "branch",
        ["releases", ..] => "release",
        ["actions", ..] => "actions",
        _ => "other",
    }
}

fn pr_group(body: Option<&Map<String, Value>>, name: &str) -> &'static str {
    let head = body
        .and_then(|b| b.get("head"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !name.is_empty() && takes_name(head, name) {
        "pr-open-own-branch"
    } else {
        "pr-open"
    }
}

fn review_group(body: Option<&Map<String, Value>>) -> &'static str {
    match body.and_then(|b| b.get("event")).and_then(Value::as_str) {
        Some("COMMENT") => "comment",
        Some("REQUEST_CHANGES") => "review-changes",
        Some("APPROVE") => "approve",
        _ => "other",
    }
}

fn patch_group(shape: &[&str], body: Option<&Map<String, Value>>) -> &'static str {
    match shape {
        ["issues" | "pulls", "#"] => body.map_or("other", issue_patch_group),
        ["issues" | "pulls", "comments", "#"] => "comment",
        ["labels", _] => "edit",
        ["git", "refs", ..] => "branch",
        ["releases", ..] => "release",
        _ => "other",
    }
}

fn issue_patch_group(body: &Map<String, Value>) -> &'static str {
    if body.contains_key("state") || body.contains_key("base") {
        "close"
    } else if body.keys().all(|key| EDIT_KEYS.contains(&key.as_str())) {
        "edit"
    } else {
        "other"
    }
}

fn put_group(shape: &[&str]) -> &'static str {
    match shape {
        ["pulls", "#", "merge"] => "merge",
        ["contents", _, ..] => "contents",
        ["pulls", "#", "update-branch"] => "branch",
        ["issues", "#", "labels"] => "edit",
        _ => "other",
    }
}

fn delete_group(shape: &[&str]) -> &'static str {
    match shape {
        ["pulls", "#", "requested_reviewers"] | ["issues", "#", "labels", ..] => "edit",
        _ => "delete",
    }
}
