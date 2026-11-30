use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::models::{MAX_MENTION_NAME_LEN, MAX_META_NAME_LEN, MAX_SCRIPT_BYTES};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowMeta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub gpu: u32,
    #[serde(default)]
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MetaError {
    #[error("the script is over 1 MiB")]
    ScriptTooLarge,
    #[error("a script begins with export const meta = {{...}}")]
    MissingHeader,
    #[error("meta must be a pure literal: {0}")]
    InvalidLiteral(String),
    #[error("meta must be a pure literal: it continues past the object")]
    TrailingContent,
    #[error("meta: {0}")]
    Decode(String),
    #[error("meta needs a name and a list of profiles")]
    MissingRequired,
    #[error(
        "meta.name must be letters, digits, dots, underscores or hyphens, at most 57 of them, and start with a letter or digit"
    )]
    InvalidName,
    #[error(
        "a reload keeps the run's meta.{field}, which is {was}, and this script has {now}; a different {field} needs a new run"
    )]
    ImmutableFieldChanged {
        field: &'static str,
        was: String,
        now: String,
    },
}

pub fn parse_meta(script: &str) -> Result<WorkflowMeta, MetaError> {
    if script.len() > MAX_SCRIPT_BYTES {
        return Err(MetaError::ScriptTooLarge);
    }
    let text = skip_space(script);
    let after_start = strip_meta_start(text).ok_or(MetaError::MissingHeader)?;
    let (literal, rest) = meta_json(skip_space(after_start))?;
    let line = rest.split('\n').next().unwrap_or("");
    let after_semis = line.trim_start_matches([' ', '\t', ';']);
    if !skip_space(after_semis)
        .trim_matches([' ', '\t', '\r'])
        .is_empty()
    {
        return Err(MetaError::TrailingContent);
    }
    let meta: WorkflowMeta =
        serde_json::from_str(&literal).map_err(|e| MetaError::Decode(e.to_string()))?;
    if meta.name.is_empty() || meta.profiles.is_empty() {
        return Err(MetaError::MissingRequired);
    }
    if !is_valid_meta_name(&meta.name) {
        return Err(MetaError::InvalidName);
    }
    Ok(meta)
}

pub fn is_valid_meta_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_META_NAME_LEN && is_valid_mention_name(name)
}

pub fn is_valid_mention_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MENTION_NAME_LEN {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn check_reload_immutability(
    current: &WorkflowMeta,
    current_repo: &str,
    next: &WorkflowMeta,
    next_repo: &str,
) -> Result<(), MetaError> {
    let cur_gpu = current.gpu.to_string();
    let next_gpu = next.gpu.to_string();
    let fields: [(&str, &str, &str); 5] = [
        ("name", &current.name, &next.name),
        ("repo", current_repo, next_repo),
        ("size", &current.size, &next.size),
        ("gpu", &cur_gpu, &next_gpu),
        ("host", &current.host, &next.host),
    ];
    for (field, was, now) in fields {
        if now != was {
            return Err(MetaError::ImmutableFieldChanged {
                field,
                was: meta_text(was),
                now: meta_text(now),
            });
        }
    }
    Ok(())
}

pub fn meta_text(value: &str) -> String {
    if value.is_empty() {
        "unset".to_owned()
    } else {
        format!("{value:?}")
    }
}

pub(crate) fn skip_space(mut text: &str) -> &str {
    loop {
        text = text.trim_start_matches([' ', '\t', '\r', '\n']);
        if let Some(after) = text.strip_prefix("//") {
            text = match after.find('\n') {
                Some(idx) => &after[idx + 1..],
                None => "",
            };
        } else if let Some(after) = text.strip_prefix("/*") {
            text = match after.find("*/") {
                Some(idx) => &after[idx + 2..],
                None => "",
            };
        } else {
            return text;
        }
    }
}

fn strip_meta_start(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("export")?;
    let rest = strip_one_or_more_ws(rest)?;
    let rest = rest.strip_prefix("const")?;
    let rest = strip_one_or_more_ws(rest)?;
    let rest = rest.strip_prefix("meta")?;
    let rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
    rest.strip_prefix('=')
}

fn strip_one_or_more_ws(text: &str) -> Option<&str> {
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    if trimmed.len() == text.len() {
        None
    } else {
        Some(trimmed)
    }
}

fn meta_json(mut text: &str) -> Result<(String, &str), MetaError> {
    let mut out = String::new();
    let mut depth: usize = 0;
    loop {
        text = skip_space(text);
        let Some(first) = text.as_bytes().first().copied() else {
            return Err(MetaError::InvalidLiteral("it does not end".to_owned()));
        };
        match first {
            b'{' | b'[' | b':' | b',' => {
                out.push(first as char);
                text = &text[1..];
                if matches!(first, b'{' | b'[') {
                    depth += 1;
                }
            }
            b'}' | b']' => {
                while out.ends_with(',') {
                    out.pop();
                }
                out.push(first as char);
                text = &text[1..];
                if depth == 0 {
                    return Err(MetaError::InvalidLiteral(format!(
                        "unexpected {:?}",
                        first as char
                    )));
                }
                depth -= 1;
                if depth == 0 {
                    return Ok((out, text));
                }
            }
            b'"' | b'\'' | b'`' => {
                let (encoded, rest) = meta_string(text)?;
                out.push_str(&encoded);
                text = rest;
            }
            _ => {
                text = parse_meta_word(text, &mut out)?;
            }
        }
    }
}

fn parse_meta_word<'a>(text: &'a str, out: &mut String) -> Result<&'a str, MetaError> {
    let word = scan_meta_word(text);
    if word.is_empty() {
        let ch = text.chars().next().unwrap_or('\0');
        return Err(MetaError::InvalidLiteral(format!("unexpected {ch:?}")));
    }
    let rest = &text[word.len()..];
    if skip_space(rest).starts_with(':') {
        let quoted =
            serde_json::to_string(word).map_err(|e| MetaError::InvalidLiteral(e.to_string()))?;
        out.push_str(&quoted);
        return Ok(rest);
    }
    if is_meta_value(word) {
        out.push_str(word);
        return Ok(rest);
    }
    Err(MetaError::InvalidLiteral(format!("unexpected {word:?}")))
}

fn scan_meta_word(text: &str) -> &str {
    let bytes = text.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'-' | b'+' | b'.') {
            end += 1;
        } else {
            break;
        }
    }
    &text[..end]
}

fn is_meta_value(word: &str) -> bool {
    if matches!(word, "true" | "false" | "null") {
        return true;
    }
    let bytes = word.as_bytes();
    let rest = if bytes.first() == Some(&b'-') {
        &bytes[1..]
    } else {
        bytes
    };
    let Some((first, tail)) = rest.split_first() else {
        return false;
    };
    if !first.is_ascii_digit() {
        return false;
    }
    tail.iter()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
}

fn meta_string(text: &str) -> Result<(String, &str), MetaError> {
    let bytes = text.as_bytes();
    let quote = bytes[0];
    let mut buf = Vec::new();
    let mut i = 1;
    while i < bytes.len() {
        let c = bytes[i];
        if c == quote {
            let decoded =
                String::from_utf8(buf).map_err(|e| MetaError::InvalidLiteral(e.to_string()))?;
            let encoded = serde_json::to_string(&decoded)
                .map_err(|e| MetaError::InvalidLiteral(e.to_string()))?;
            return Ok((encoded, &text[i + 1..]));
        }
        if c == b'$' && quote == b'`' && text[i..].starts_with("${") {
            return Err(MetaError::InvalidLiteral(
                "a template holds a value".to_owned(),
            ));
        }
        if c == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'n' => buf.push(b'\n'),
                b't' => buf.push(b'\t'),
                other => buf.push(other),
            }
        } else {
            buf.push(c);
        }
        i += 1;
    }
    Err(MetaError::InvalidLiteral(
        "a string does not end".to_owned(),
    ))
}
