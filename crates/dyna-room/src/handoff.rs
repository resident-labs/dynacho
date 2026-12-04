use dyna_handoff::COVERAGE_PREFIX;
use serde::{Deserialize, Serialize};

const INLINE_SEPARATOR: &str = "\n\nUser message:\n";
pub const HANDOFF_MARKS_PAGE: usize = 64;

#[derive(Debug, Deserialize, Serialize)]
pub struct HandoffMarkersReq {
    pub session_id: String,
    pub seqs: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct HandoffMark {
    pub seq: u64,
    pub prefix_bytes: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HandoffMarkersRes {
    pub marks: Vec<HandoffMark>,
}

pub fn compose_inline(context: &str, input: &str) -> (String, usize) {
    (
        format!("{context}{INLINE_SEPARATOR}{input}"),
        context.len() + INLINE_SEPARATOR.len(),
    )
}

pub fn could_carry_inline(content: &str) -> bool {
    content.starts_with(COVERAGE_PREFIX)
}

pub fn split_marked_input(content: &str, prefix_bytes: usize) -> Option<(&str, &str)> {
    let (prefix, input) = content.split_at_checked(prefix_bytes)?;
    Some((prefix.strip_suffix(INLINE_SEPARATOR)?, input))
}

#[cfg(test)]
mod tests;
