use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct StepKeyInput<'a> {
    pub op: &'a str,
    pub payload: &'a Value,
    pub opts: Option<&'a Value>,
    pub parent: &'a str,
    pub effective_profile: &'a str,
    pub scope: &'a str,
}

#[derive(Debug, Clone, Default)]
pub struct StepKeyTracker {
    seen: HashMap<String, usize>,
}

impl StepKeyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_key(&mut self, input: &StepKeyInput<'_>) -> String {
        let base = base_step_key(input);
        let entry = self.seen.entry(base.clone()).or_insert(0);
        let ordinal = *entry;
        *entry += 1;
        if ordinal > 0 {
            sha256_hex(format!("{base}#{ordinal}").as_bytes())
        } else {
            base
        }
    }
}

pub fn base_step_key(input: &StepKeyInput<'_>) -> String {
    let clean_opts = match input.opts {
        Some(value) => strip_lane(value),
        None => Value::Null,
    };
    let mut parts = vec![
        Value::String(input.op.to_owned()),
        input.payload.clone(),
        clean_opts,
        Value::String(input.parent.to_owned()),
        Value::String(input.effective_profile.to_owned()),
    ];
    if !input.scope.is_empty() {
        parts.push(Value::String(input.scope.to_owned()));
    }
    let encoded = canonical_json(&Value::Array(parts));
    sha256_hex(encoded.as_bytes())
}

pub fn strip_lane(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut next = serde_json::Map::new();
            for (k, v) in map {
                if k != "lane" {
                    next.insert(k.clone(), v.clone());
                }
            }
            Value::Object(next)
        }
        other => other.clone(),
    }
}

pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&str, &Value> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            out.push('{');
            for (i, (k, v)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(encoded) = serde_json::to_string(k) {
                    out.push_str(&encoded);
                }
                out.push(':');
                write_canonical(v, out);
            }
            out.push('}');
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}
