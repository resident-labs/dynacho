use crate::types::Surface;
use serde::{Deserialize, Serialize};

pub const INPUT_PROVENANCE_PAGE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputOrigin {
    Unmarked,
    Owner,
    Engine,
    Session {
        session_id: String,
        name: String,
    },
    Sibling {
        room: String,
        session_name: String,
    },
    Service {
        name: String,
    },
    Subscription {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputSpan {
    pub body_start: usize,
    pub body_end: usize,
    pub origin: InputOrigin,
    pub surface: Surface,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputProvenance {
    pub seq: u64,
    pub prompt_bytes: usize,
    pub spans: Vec<InputSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputProvenanceReq {
    pub session_id: String,
    #[serde(default)]
    pub after_mark_seq: u64,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputProvenanceRes {
    #[serde(default)]
    pub marks: Vec<InputProvenance>,
    #[serde(default)]
    pub next_cursor: u64,
}

impl InputProvenance {
    pub fn validated_spans<'a>(
        &'a self,
        content: &'a str,
        prefix_bytes: usize,
    ) -> Option<(&'a [InputSpan], &'a str)> {
        if self.spans.is_empty()
            || prefix_bytes > self.prompt_bytes
            || self.prompt_bytes > content.len()
            || !content.is_char_boundary(self.prompt_bytes)
        {
            return None;
        }
        let suffix = &content[self.prompt_bytes..];
        if !suffix.is_empty() && !(suffix.starts_with("\n\n[Attachments: ") && suffix.ends_with(']'))
        {
            return None;
        }
        let mut cursor = prefix_bytes;
        for span in &self.spans {
            if span.body_start < cursor
                || span.body_start > span.body_end
                || span.body_end > self.prompt_bytes
                || !content.is_char_boundary(span.body_start)
                || !content.is_char_boundary(span.body_end)
            {
                return None;
            }
            cursor = span.body_end;
        }
        Some((&self.spans, suffix.trim()))
    }
}

#[cfg(test)]
mod tests;
