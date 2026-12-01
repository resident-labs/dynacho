use serde_json::{Map, Value, json};

use crate::rest::Normalised;

const TEXT_CAP: usize = 1500;
const TEXT_FIELDS: [&str; 9] = [
    "title",
    "body",
    "message",
    "event",
    "state",
    "base",
    "head",
    "merge_method",
    "branch",
];

fn clip(text: &str) -> String {
    if text.chars().count() <= TEXT_CAP {
        return text.to_owned();
    }
    let cut: String = text.chars().take(TEXT_CAP).collect();
    format!("{cut}…")
}

fn names(value: &Value) -> String {
    let items: Vec<String> = value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("name").and_then(Value::as_str))
                })
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    items.join(", ")
}

fn field_lines(map: &Map<String, Value>) -> Vec<String> {
    let mut lines = Vec::new();
    for key in TEXT_FIELDS {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            lines.push(format!("{key}: {}", clip(text)));
        }
    }
    for key in ["labels", "assignees"] {
        if let Some(value) = map.get(key) {
            lines.push(format!("{key}: {}", names(value)));
        }
    }
    lines
}

fn contents_lines(norm: &Normalised, map: &Map<String, Value>) -> Vec<String> {
    let file = norm.path.splitn(6, '/').nth(5).unwrap_or("");
    let size = map
        .get("content")
        .and_then(Value::as_str)
        .map_or(0, |encoded| encoded.len() / 4 * 3);
    let mut lines = vec![format!("file: {file}")];
    for key in ["branch", "message"] {
        if let Some(text) = map.get(key).and_then(Value::as_str) {
            lines.push(format!("{key}: {}", clip(text)));
        }
    }
    lines.push(format!("size: about {size} bytes"));
    lines
}

fn unknown_lines(body: &Value) -> Vec<String> {
    let size = body.to_string().len();
    let keys: Vec<&str> = body
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    vec![format!(
        "body not understood: {size} bytes, keys: {}",
        keys.join(", ")
    )]
}

fn body_lines(norm: &Normalised, group: &str) -> Vec<String> {
    let Some(map) = norm.body.as_object() else {
        return Vec::new();
    };
    let lines = if group == "contents" && norm.method == "PUT" {
        contents_lines(norm, map)
    } else {
        field_lines(map)
    };
    if lines.is_empty() && !map.is_empty() {
        return unknown_lines(&norm.body);
    }
    lines
}

pub(crate) fn describe(norm: &Normalised, group: &str) -> (String, Value) {
    let request = format!("{} {}", norm.method, norm.target());
    let summary = format!("GitHub {group}: {request}");
    let card = json!({
        "title": summary,
        "body": body_lines(norm, group).join("\n"),
        "details": { "method": norm.method, "path": norm.path, "group": group },
    });
    (summary, card)
}
