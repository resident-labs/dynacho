use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

pub fn tool_specs() -> Vec<ToolSpec> {
    vec![post_tool_spec(), session_tool_spec()]
}

fn post_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "post",
        description: "Post a message to the room feed or mention sessions (@name, @parent, @children, @siblings, @root).",
        parameters: json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "mentions": { "type": "array", "items": { "type": "string" } },
                "reply_to": { "type": "string" },
                "end_turn": { "type": "boolean" }
            },
            "required": ["text"]
        }),
    }
}

fn session_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "session",
        description: "Manage sessions in the room tree: start, close, move, list, or set_profile. start without a profile gives the new session yours. set_profile takes session and profile and changes which profile that session runs on; you may change your own session's or one you manage. Every change, your own included, is a session.set_profile request that climbs the session tree to a session with authority over it; root's own run at once. The new profile applies from that session's next model step, and its context window and vision follow from its next turn.",
        parameters: json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["start", "close", "move", "list", "set_profile"] },
                "name": { "type": "string" },
                "parent": { "type": "string" },
                "session": { "type": "string" },
                "new_parent": { "type": "string" },
                "goal": { "type": "string" },
                "done_when": { "type": "string" },
                "brief": { "type": "string" },
                "profile": { "type": "string" },
                "host": { "type": "string" }
            },
            "required": ["action"]
        }),
    }
}
