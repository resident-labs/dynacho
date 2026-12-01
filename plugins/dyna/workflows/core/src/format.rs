use serde_json::Value;

use crate::models::{
    MAX_INLINE_DATA_BYTES, MAX_LANE_RUNES, MAX_STATUS_LINE_RUNES, MAX_STEP_DETAIL_BYTES,
    MAX_STEP_NAME_RUNES, MAX_STEP_RESULT_BYTES, StatusLine, StepKind, WorkflowState,
    WorkflowStepRecord,
};

pub trait SecretMasker {
    fn mask(&self, text: &str) -> String;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopMasker;

impl SecretMasker for NoopMasker {
    fn mask(&self, text: &str) -> String {
        text.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataDelivery {
    Inline(String),
    Attachment { content: String, filename: String },
}

#[derive(Debug, Clone)]
pub struct RunReplyInput<'a> {
    pub run_name: &'a str,
    pub state: WorkflowState,
    pub is_subscription: bool,
    pub final_text: &'a str,
    pub data_json: Option<&'a str>,
    pub error: &'a str,
    pub failed_count: usize,
    pub failed_steps: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReply {
    pub suppressed: bool,
    pub text: String,
    pub error: String,
    pub data: Option<DataDelivery>,
}

pub fn normalize_status_line(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(MAX_STATUS_LINE_RUNES - 1).collect();
    match chars.next() {
        None => prefix,
        Some(last) => match chars.next() {
            None => format!("{prefix}{last}"),
            Some(_) => format!("{prefix}…"),
        },
    }
}

pub fn normalize_lane(lane: &str) -> String {
    lane.trim().chars().take(MAX_LANE_RUNES).collect()
}

pub fn step_display_name(kind: StepKind, label: &str, detail: &str) -> String {
    if !label.is_empty() {
        return label.to_owned();
    }
    let first_line = detail.trim().split('\n').next().unwrap_or("");
    let clipped: String = first_line.chars().take(MAX_STEP_NAME_RUNES).collect();
    format!("{}: {clipped}", kind.as_str())
}

pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn truncate_step_detail(detail: &str) -> &str {
    truncate_utf8_bytes(detail, MAX_STEP_DETAIL_BYTES)
}

pub fn truncate_raw_text(raw: &str) -> &str {
    truncate_utf8_bytes(raw, MAX_STEP_RESULT_BYTES)
}

pub fn check_step_result_size(json_bytes: usize) -> Result<(), String> {
    if json_bytes > MAX_STEP_RESULT_BYTES {
        return Err(format!(
            "the result is {json_bytes} bytes, over the limit of {MAX_STEP_RESULT_BYTES}"
        ));
    }
    Ok(())
}

pub fn mask_step_summary(step: &mut WorkflowStepRecord, masker: &dyn SecretMasker) {
    step.name = masker.mask(&step.name);
    step.reason = masker.mask(&step.reason);
}

pub fn mask_step_output(
    detail: &str,
    result: &str,
    raw_text: &str,
    masker: &dyn SecretMasker,
) -> (String, String, String) {
    (
        masker.mask(detail),
        masker.mask(result),
        masker.mask(raw_text),
    )
}

pub fn mask_status_lines(lines: &[StatusLine], masker: &dyn SecretMasker) -> Vec<StatusLine> {
    lines
        .iter()
        .map(|line| StatusLine {
            text: masker.mask(&line.text),
            at_ms: line.at_ms,
        })
        .collect()
}

pub fn decide_data_delivery(json_data: &str, filename: &str) -> DataDelivery {
    if json_data.len() <= MAX_INLINE_DATA_BYTES {
        DataDelivery::Inline(json_data.to_owned())
    } else {
        DataDelivery::Attachment {
            content: json_data.to_owned(),
            filename: filename.to_owned(),
        }
    }
}

pub fn format_run_reply(input: &RunReplyInput<'_>) -> RunReply {
    let data_non_empty = input.data_json.filter(|s| !s.is_empty());
    let empty_subscription = input.is_subscription
        && input.state == WorkflowState::Done
        && ((input.final_text.is_empty() && data_non_empty.is_none())
            || data_non_empty == Some("null"));
    if empty_subscription {
        return RunReply {
            suppressed: true,
            text: String::new(),
            error: String::new(),
            data: None,
        };
    }
    let (data, mut text) = done_data_and_text(input, data_non_empty);
    let failed = failed_steps_suffix(input.failed_count, input.failed_steps);
    match input.state {
        WorkflowState::Failed => RunReply {
            suppressed: false,
            text: String::new(),
            error: format!("workflow {}: {}{failed}", input.run_name, input.error),
            data: None,
        },
        WorkflowState::Stopped => RunReply {
            suppressed: false,
            text: format!("Workflow {} stopped.{failed}", input.run_name),
            error: String::new(),
            data: None,
        },
        WorkflowState::Done | WorkflowState::Running => {
            if text.is_empty() {
                text = format!("Workflow {} finished.{failed}", input.run_name);
            } else {
                text.push_str(&failed);
            }
            RunReply {
                suppressed: false,
                text,
                error: String::new(),
                data,
            }
        }
    }
}

fn done_data_and_text(
    input: &RunReplyInput<'_>,
    data_non_empty: Option<&str>,
) -> (Option<DataDelivery>, String) {
    if input.state != WorkflowState::Done {
        return (None, String::new());
    }
    match data_non_empty {
        Some(raw) => (
            Some(decide_data_delivery(raw, "result.json")),
            format!("Workflow {} finished.", input.run_name),
        ),
        None => (None, input.final_text.to_owned()),
    }
}

fn failed_steps_suffix(failed_count: usize, failed_steps: &[String]) -> String {
    if failed_count == 0 {
        return String::new();
    }
    format!(
        "\n\nFailed steps ({failed_count}): {}",
        failed_steps.join(", ")
    )
}

pub fn last_fenced_block(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut last: Option<String> = None;
    let mut fence_len: usize = 0;
    let mut start_line: usize = 0;
    for (i, raw) in lines.iter().enumerate() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim_start_matches([' ', '\t']);
        let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
        let after = &trimmed[ticks..];
        if fence_len == 0 {
            if ticks >= 3 && !after.contains('`') {
                fence_len = ticks;
                start_line = i + 1;
            }
            continue;
        }
        if ticks >= fence_len && after.trim().is_empty() {
            last = Some(lines[start_line..i].join("\n").trim().to_owned());
            fence_len = 0;
        }
    }
    last
}

struct ContainerScan {
    first_open: usize,
    total_opens: usize,
    budget: usize,
}

impl ContainerScan {
    fn find_start(&mut self, raw: &[u8], end: usize) -> Option<usize> {
        let mut stack: Vec<u8> = Vec::new();
        let mut in_string = false;
        let mut i = end;
        loop {
            if self.budget == 0 {
                return None;
            }
            self.budget -= 1;
            let c = raw[i];
            if c == b'"' {
                let slashes = count_preceding_slashes(raw, self.first_open, i);
                if slashes.is_multiple_of(2) {
                    in_string = !in_string;
                }
                self.budget = self.budget.saturating_sub(slashes);
                if i <= self.first_open + slashes {
                    return None;
                }
                i -= slashes + 1;
                continue;
            }
            if !in_string && let Some(done) = self.step_bracket(c, i, &mut stack) {
                return done;
            }
            if i == self.first_open {
                return None;
            }
            i -= 1;
        }
    }

    fn step_bracket(&self, c: u8, pos: usize, stack: &mut Vec<u8>) -> Option<Option<usize>> {
        match c {
            b'}' => {
                stack.push(b'{');
                (stack.len() > self.total_opens).then_some(None)
            }
            b']' => {
                stack.push(b'[');
                (stack.len() > self.total_opens).then_some(None)
            }
            b'{' | b'[' => {
                if stack.pop() != Some(c) {
                    return Some(None);
                }
                stack.is_empty().then_some(Some(pos))
            }
            _ => None,
        }
    }
}

fn count_preceding_slashes(raw: &[u8], first_open: usize, pos: usize) -> usize {
    let mut count = 0;
    let mut j = pos;
    while j > first_open && raw[j - 1] == b'\\' {
        count += 1;
        j -= 1;
    }
    count
}

pub fn last_json_container(raw: &[u8]) -> Option<&[u8]> {
    let first_open = raw.iter().position(|&b| b == b'{' || b == b'[')?;
    let total_opens = raw[first_open..]
        .iter()
        .filter(|&&b| b == b'{' || b == b'[')
        .count();
    let max_budget = 8usize << 20;
    let initial_budget = raw.len().saturating_mul(4).clamp(4096, max_budget);
    let mut scan = ContainerScan {
        first_open,
        total_opens,
        budget: initial_budget,
    };
    let mut end = raw.len().saturating_sub(1);
    while end > first_open && scan.budget > 0 {
        if (raw[end] == b'}' || raw[end] == b']')
            && let Some(start) = scan.find_start(raw, end)
        {
            let candidate = &raw[start..=end];
            scan.budget = scan.budget.saturating_sub(candidate.len());
            if serde_json::from_slice::<Value>(candidate).is_ok() {
                return Some(candidate);
            }
        }
        end -= 1;
    }
    None
}

pub fn extract_json_candidates(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    let mut out = Vec::new();
    if !trimmed.is_empty() {
        out.push(trimmed.to_owned());
    }
    let block = last_fenced_block(trimmed);
    if let Some(ref b) = block
        && !b.is_empty()
        && b != trimmed
    {
        out.push(b.clone());
    }
    if let Some(container) = last_json_container(trimmed.as_bytes())
        && let Ok(s) = std::str::from_utf8(container)
    {
        let matches_block = block.as_deref() == Some(s);
        if s.len() != trimmed.len() && !matches_block {
            out.push(s.to_owned());
        }
    }
    out
}

pub fn extract_json_value<F>(text: &str, validate: F) -> Result<Value, String>
where
    F: Fn(&Value) -> Result<(), String>,
{
    let candidates = extract_json_candidates(text);
    if candidates.is_empty() {
        return Err("it is not JSON: empty text".to_owned());
    }
    let mut last_err = String::new();
    for candidate in candidates {
        match parse_and_validate_candidate(&candidate, &validate) {
            Ok(value) => return Ok(value),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

fn parse_and_validate_candidate<F>(candidate: &str, validate: &F) -> Result<Value, String>
where
    F: Fn(&Value) -> Result<(), String>,
{
    if candidate.len() > MAX_STEP_RESULT_BYTES {
        return Err(format!(
            "the result is {} bytes, over the limit of {MAX_STEP_RESULT_BYTES}; write it to a file and return its path in the shape the schema allows",
            candidate.len()
        ));
    }
    let value: Value =
        serde_json::from_str(candidate).map_err(|e| format!("it is not JSON: {e}"))?;
    validate(&value)?;
    let encoded_len = serde_json::to_vec(&value)
        .map_err(|e| e.to_string())?
        .len();
    if encoded_len > MAX_STEP_RESULT_BYTES {
        return Err(format!(
            "the encoded result is {encoded_len} bytes, over the limit of {MAX_STEP_RESULT_BYTES}; write it to a file and return its path in the shape the schema allows"
        ));
    }
    Ok(value)
}

pub fn unwrap_structured_output_result<F>(raw_result: &Value, validate: F) -> Result<Value, String>
where
    F: Fn(&Value) -> Result<(), String>,
{
    let direct_err = match validate(raw_result) {
        Ok(()) => return Ok(raw_result.clone()),
        Err(err) => err,
    };
    if let Some(encoded) = raw_result.as_str()
        && let Ok(decoded) = serde_json::from_str::<Value>(encoded)
        && validate(&decoded).is_ok()
    {
        return Ok(decoded);
    }
    Err(direct_err)
}
