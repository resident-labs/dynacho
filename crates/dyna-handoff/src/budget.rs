const DEFAULT_TOKEN_CAP: u64 = 16_000;
const BYTE_CAP: u64 = 64_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub max_tokens: Option<u64>,
    pub auto_compact_threshold: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
pub struct BudgetInput<'a> {
    pub token_cap: Option<u64>,
    pub user_text: &'a str,
    pub attachments: &'a [AttachmentKind],
    pub model_context_window: Option<u64>,
    pub native_context_estimate: u64,
    pub usage: Option<ContextUsage>,
}

pub fn handoff_budget(input: BudgetInput<'_>) -> usize {
    let cap = input
        .token_cap
        .unwrap_or(DEFAULT_TOKEN_CAP)
        .clamp(1_024, 64_000);
    let byte_cap = (cap * 4).min(BYTE_CAP);
    let reported_max = input.usage.and_then(|usage| usage.max_tokens);
    let compact_at = input.usage.and_then(|usage| usage.auto_compact_threshold);
    let window = input
        .model_context_window
        .or(reported_max)
        .unwrap_or(128_000)
        .min(reported_max.unwrap_or(u64::MAX))
        .min(compact_at.unwrap_or(u64::MAX));
    let native = input
        .usage
        .map_or(input.native_context_estimate, |usage| usage.used_tokens);
    let current = input.attachments.iter().fold(
        json_string_bytes(input.user_text) as u64,
        |sum, attachment| {
            sum.saturating_add(match attachment {
                AttachmentKind::Image => 8_192,
                AttachmentKind::Other => 4_096,
            })
        },
    );
    let reserve = window.div_ceil(4).max(16_000).min(window.div_ceil(2));
    window
        .saturating_sub(native)
        .saturating_sub(current)
        .saturating_sub(reserve)
        .min(byte_cap) as usize
}

pub(crate) fn json_string_bytes(text: &str) -> usize {
    2 + text
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 2,
            byte if byte < 0x20 => 6,
            _ => 1,
        })
        .sum::<usize>()
}

#[cfg(test)]
#[path = "budget_tests.rs"]
mod tests;
