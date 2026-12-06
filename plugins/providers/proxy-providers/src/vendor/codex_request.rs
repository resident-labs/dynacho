use nacho_contracts::llm::{
    ChatMessage, CompleteReq, ImageAttachment, ReasoningEffort, ToolDef,
};
use serde_json::{Map, Value, json};

pub fn build_codex_request_body(req: &CompleteReq) -> Value {
    let mut instructions = Vec::new();
    let mut input = Vec::new();
    for msg in &req.messages {
        append_chat_message(msg, &mut instructions, &mut input);
    }
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(req.config.model.trim().to_owned()));
    body.insert("instructions".to_owned(), Value::String(instructions.join("\n\n")));
    body.insert("input".to_owned(), Value::Array(input));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("store".to_owned(), Value::Bool(false));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req.tools.iter().map(translate_tool_def).collect();
        body.insert("tools".to_owned(), Value::Array(tools));
        body.insert("parallel_tool_calls".to_owned(), Value::Bool(true));
    }
    if let Some(effort) = req.config.reasoning_effort.and_then(reasoning_effort_str) {
        body.insert(
            "reasoning".to_owned(),
            json!({ "effort": effort, "summary": "auto" }),
        );
    }
    if let Some(session_id) = req
        .stream_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.insert(
            "prompt_cache_key".to_owned(),
            Value::String(session_id.to_owned()),
        );
    }
    Value::Object(body)
}

fn append_chat_message(
    msg: &ChatMessage,
    instructions: &mut Vec<String>,
    input: &mut Vec<Value>,
) {
    match msg.role.trim().to_ascii_lowercase().as_str() {
        "system" | "developer" => {
            let trimmed = msg.content.trim();
            if !trimmed.is_empty() {
                instructions.push(trimmed.to_owned());
            }
        }
        "assistant" => append_assistant_message(msg, input),
        "tool" => append_tool_message(msg, input),
        _ => append_user_message(msg, input),
    }
}

fn append_tool_message(msg: &ChatMessage, input: &mut Vec<Value>) {
    let call_id = msg.tool_call_id.clone().unwrap_or_default();
    let output = if msg.images.is_empty() {
        Value::String(msg.content.clone())
    } else {
        let mut parts = Vec::with_capacity(msg.images.len() + 1);
        parts.push(json!({ "type": "input_text", "text": msg.content }));
        for img in &msg.images {
            parts.push(translate_image_attachment(img));
        }
        Value::Array(parts)
    };
    input.push(json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": output,
    }));
}

fn append_user_message(msg: &ChatMessage, input: &mut Vec<Value>) {
    let mut parts = Vec::new();
    if !msg.content.is_empty() || msg.images.is_empty() {
        parts.push(json!({ "type": "input_text", "text": msg.content }));
    }
    for img in &msg.images {
        parts.push(translate_image_attachment(img));
    }
    input.push(json!({
        "type": "message",
        "role": "user",
        "content": parts,
    }));
}

fn append_assistant_message(msg: &ChatMessage, input: &mut Vec<Value>) {
    if !msg.content.is_empty() {
        input.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": msg.content }],
        }));
    }
    for tc in &msg.tool_calls {
        input.push(json!({
            "type": "function_call",
            "call_id": tc.id,
            "name": tc.name,
            "arguments": tc.arguments,
        }));
    }
}

fn translate_image_attachment(img: &ImageAttachment) -> Value {
    let mime = if img.mime_type.trim().is_empty() {
        "image/png"
    } else {
        img.mime_type.trim()
    };
    let data_url = format!("data:{mime};base64,{}", img.data_base64);
    json!({
        "type": "input_image",
        "image_url": data_url,
    })
}

fn translate_tool_def(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
    })
}

fn reasoning_effort_str(effort: ReasoningEffort) -> Option<&'static str> {
    match effort {
        ReasoningEffort::Off => None,
        ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High => Some("high"),
        ReasoningEffort::Extra => Some("xhigh"),
    }
}

pub fn build_routing_hint(model: &str, payload: &Value) -> Option<String> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let tier = payload
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match tier {
        Some(t) => Some(format!("model={model};tier={t}")),
        None => Some(format!("model={model}")),
    }
}

pub(crate) fn is_codex_compression_target(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let host = authority.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case("chatgpt.com") && path.starts_with("backend-api/codex/")
}
